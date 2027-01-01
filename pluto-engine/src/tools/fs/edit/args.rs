//! The shapes `edit_file` accepts, and the leniencies that widen them.
//!
//! Every coercion here exists because models send that shape.
//! Kept apart from the planner so a change to what is *accepted* cannot quietly
//! become a change to what is *done*.

use serde::Deserialize;
use serde::de::Error as _;

use schemars::JsonSchema;

use crate::tools::external::PathArgument;
use crate::tools::fs::validate_digest;

/// Advertised in snake_case only; the camelCase aliases exist because
/// `deny_unknown_fields` turns a model reaching for `oldText` into a hard
/// failure that costs a full context resend to recover from.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct EditFileArgs {
    /// Path to edit. Absolute, or relative to the workspace root. Required
    /// unless `files` is given.
    #[serde(default, alias = "absolutePath")]
    pub(super) absolute_path: Option<String>,
    /// Edit several files in one batch: `[{absolute_path, edits}, …]`.
    /// Mutually exclusive with the single-file `absolute_path`/`edits` pair.
    ///
    /// A cross-file rename is the case this exists for. As N separate calls it
    /// is N trust gates, N diffs in context, and a half-applied rename the
    /// model has to detect and finish; here every file is resolved before any
    /// is written, so a bad anchor in the last file means nothing was written
    /// anywhere.
    #[serde(default, deserialize_with = "optional_files")]
    pub(super) files: Option<Vec<FileEdits>>,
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
    pub(super) edits: Option<Vec<TextEdit>>,
    #[serde(alias = "expectedSha256")]
    pub(super) expected_sha256: Option<String>,
    /// Resolve every hunk and return the diff the edit would produce without
    /// writing anything. Defaults to false. For checking a risky batch before
    /// committing to it; a preview does not count as having seen the result,
    /// so the following real edit is unaffected.
    #[serde(default, deserialize_with = "lenient_bool")]
    pub(super) preview: bool,
}

/// One file's share of a multi-file batch.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct FileEdits {
    /// Path to edit. Absolute, or relative to the workspace root.
    #[serde(alias = "absolutePath")]
    pub(super) absolute_path: String,
    #[schemars(length(min = 1))]
    #[serde(deserialize_with = "one_or_many_edits")]
    pub(super) edits: Vec<TextEdit>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct TextEdit {
    /// Non-empty text that must occur exactly once in the original file.
    /// Prefer the smallest anchor that is still unique: a single distinctive
    /// line beats a multi-line block, which is likelier to carry stale or
    /// reindented context and miss.
    #[serde(alias = "oldText")]
    pub(super) old_text: String,
    /// Replacement text. It must differ from `old_text`.
    #[serde(alias = "newText")]
    pub(super) new_text: String,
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
    pub(super) replace_all: bool,
}

/// Dispatched on the JSON type rather than with `#[serde(untagged)]`.
///
/// `untagged` looks like the obvious encoding and is the wrong one here: it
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
pub(super) fn one_or_many_edits<'de, D>(
    deserializer: D,
) -> std::result::Result<Vec<TextEdit>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    from_edit_value(serde_json::Value::deserialize(deserializer)?).map_err(D::Error::custom)
}

/// The array-or-one dispatch, over an already-extracted value.
///
/// Split from the `Deserializer` entry point so the optional form can inspect
/// the value for `null` first and still share this, rather than reimplementing
/// the dispatch and drifting from it.
pub(super) fn from_edit_value(value: serde_json::Value) -> serde_json::Result<Vec<TextEdit>> {
    let value = unwrap_stringified_json(value);
    if value.is_array() {
        serde_json::from_value(value)
    } else {
        serde_json::from_value(value).map(|edit: TextEdit| vec![edit])
    }
}

/// A boolean that a model may have spelled as a string.
///
/// `"replace_all": "true"` is a common double-encoding, like a stringified
/// `edits` array: the intent is not in doubt, and refusing costs a round trip.
/// An explicit `null` means the field was not supplied, so it takes the default
/// rather than becoming `invalid type: null, expected a boolean`.
///
/// Anything that is not recognisably a boolean is still refused — the point is
/// to accept a different *encoding* of a true or false, not to coerce arbitrary
/// values into one.
pub(super) fn lenient_bool<'de, D>(deserializer: D) -> std::result::Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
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
/// The meaning is never in doubt, so accepting it is the same trade the
/// bare-object and camelCase leniencies already make.
///
/// Shared by `edits` and `files` so both accept the same shapes; `files` is the
/// field a model reaches for on the multi-file renames most likely to be
/// double-encoded.
///
/// Only unwrapped when the string actually parses to a container. A string that
/// is merely malformed is returned untouched, so its error still names the
/// expected type rather than becoming a JSON parse error about an encoding the
/// caller did not know it had applied.
pub(super) fn unwrap_stringified_json(value: serde_json::Value) -> serde_json::Value {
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
pub(super) fn optional_one_or_many_edits<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Vec<TextEdit>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // An explicit `null` means the same thing as omitting the field, and saying
    // so here is what lets `normalize_shape` answer with "edits is required
    // alongside absolute_path". Left to serde it becomes `invalid type: null,
    // expected struct TextEdit`, which describes the encoding rather than the
    // mistake.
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
pub(super) fn optional_files<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Vec<FileEdits>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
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

/// A valid call. Each file keeps the argument its path came from.
pub(super) struct EditRequest {
    pub(super) files: Vec<(PathArgument, FileEdits)>,
    pub(super) preview: bool,
    pub(super) expected_sha256: Option<String>,
}

impl EditRequest {
    pub(super) fn parse(raw_args: &str) -> crate::tools::Result<Self> {
        normalize_shape(serde_json::from_str(raw_args)?)
    }
}

/// Collapse the two accepted request shapes into the one the worker runs on.
///
/// Classified once, here, rather than by asking `files.is_some()` at each of
/// the places that would otherwise need to know: a shape decided in one place
/// cannot be decided inconsistently in another.
fn normalize_shape(args: EditFileArgs) -> crate::tools::Result<EditRequest> {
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
                .into_iter()
                .enumerate()
                .map(|(index, file)| (PathArgument::InFiles(index), file))
                .collect()
        }
        (None, Some(absolute_path), Some(edits)) => vec![(
            PathArgument::Named("absolute_path"),
            FileEdits {
                absolute_path,
                edits,
            },
        )],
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
        // them. It already has the signature; what it needs is a literal call
        // to copy.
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
    for (_, file) in &files {
        if file.edits.is_empty() {
            return Err(anyhow::anyhow!("edits must not be empty").into());
        }
    }
    validate_digest(expected_sha256.as_deref())?;
    Ok(EditRequest {
        files,
        preview,
        expected_sha256,
    })
}
