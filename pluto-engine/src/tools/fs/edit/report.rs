//! Rendering a plan into the JSON the model reads.
//!
//! Import direction is one-way: the planner calls into this, and nothing here
//! decides anything about an edit.

use super::FilePlan;
use crate::tools::context::TargetPath;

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
pub(super) fn extra_report_fields(replacement_count: usize) -> serde_json::Value {
    serde_json::json!({ "replacement_count": replacement_count })
}

pub(super) fn append_changed_since_note(
    report: String,
    paths: Vec<String>,
    is_batch: bool,
) -> String {
    if paths.is_empty() {
        return report;
    }
    let note = if is_batch {
        format!(
            "These files changed since this session last read or wrote them: {}.",
            paths.join(", ")
        )
    } else {
        "The file changed since this session last read or wrote it.".to_string()
    };
    let mut value: serde_json::Value = serde_json::from_str(&report).unwrap_or_else(|error| {
        tracing::warn!(%error, "edit_file could not parse its report to append a revision note");
        serde_json::json!({ "report_unavailable": report.clone() })
    });
    if let Some(object) = value.as_object_mut() {
        if let Some(existing) = object
            .get("note")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
        {
            object.insert(
                "note".to_string(),
                serde_json::json!(format!("{existing} {note}")),
            );
        } else {
            object.insert("note".to_string(), serde_json::json!(note));
        }
    }
    value.to_string()
}

/// A preview's report: the diff the edit *would* produce, with the fields that
/// would be lies attached to an unwritten file removed.
///
/// Built by hand rather than through [`mutation_report`] because that reports
/// `sha256` and `final_size` of a file on disk. Here there is no such file, and
/// a digest a model could pass back as `expected_sha256` for a revision that
/// does not exist is worse than no digest at all.
pub(super) fn preview_report(
    target: &TargetPath,
    workspace: &std::path::Path,
    previous: &str,
    updated: &str,
    replacement_count: usize,
) -> String {
    let full = mutation_report(
        "preview",
        target,
        workspace,
        previous,
        updated,
        extra_report_fields(replacement_count),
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
                "Preview only — nothing was written. Re-send the identical request without \
                 preview to apply it."
            ),
        );
    }
    report.to_string()
}
