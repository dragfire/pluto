//! Rendering a plan into the JSON the model reads.
//!
//! Import direction is one-way: the planner calls into this, and nothing here
//! decides anything about an edit.

use super::FilePlan;
use crate::tools::context::WorkspacePath;

use crate::tools::fs::mutation_report;

/// One file's report verbatim, or an envelope naming every file in the batch.
///
/// The single-file shape's report is unchanged byte-for-byte: `files` is an
/// addition, and a caller that never uses it must not have to learn a new
/// result format to keep working.
pub(super) fn batch_report(plans: &[FilePlan], render: impl Fn(&FilePlan) -> String) -> String {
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

/// The fields this tool adds to every [`mutation_report`], preview or not.
pub(super) fn extra_report_fields(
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
pub(super) fn preview_report(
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
