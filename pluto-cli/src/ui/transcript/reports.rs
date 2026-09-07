//! Pure conversion of engine reports into transcript content.
//!
//! These functions deliberately return content instead of touching `Screen`.
//! The coordinator decides whether a report is user-visible and when the
//! resulting blocks may be cemented; this module only owns the stable wording
//! and payload shape.

use pluto_engine::agent::ToolStatus;
use pluto_engine::models::{MetadataStatus, ProviderRefreshStatus, RefreshReport};
use pluto_engine::tools::{DiffError, DiffOutcome};

use super::content::LiveContent;

/// Build the notices for an explicitly requested model refresh.
pub(crate) fn refresh_messages(report: &RefreshReport) -> Vec<String> {
    if !report.reason.is_explicit() {
        return Vec::new();
    }

    let mut messages = Vec::new();
    for outcome in &report.outcomes {
        let message = match &outcome.status {
            ProviderRefreshStatus::Updated(summary) => format!(
                "{}: Updated just now · {} added, {} changed, {} removed{}",
                outcome.provider,
                summary.added.len(),
                summary.updated.len(),
                summary.removed.len(),
                if summary.rejected == 0 {
                    String::new()
                } else {
                    format!(", {} rejected", summary.rejected)
                }
            ),
            ProviderRefreshStatus::Failed {
                reason,
                cached_models,
                ..
            } => format!(
                "{}: refresh failed: {reason}{}",
                outcome.provider,
                if *cached_models == 0 {
                    "; no cached models remain".to_string()
                } else {
                    format!("; {cached_models} cached models remain available")
                }
            ),
            ProviderRefreshStatus::Superseded { .. } => format!(
                "{}: refresh superseded by a newer request",
                outcome.provider
            ),
            ProviderRefreshStatus::SkippedFresh
            | ProviderRefreshStatus::SkippedDisabled
            | ProviderRefreshStatus::RetryCoolingDown => continue,
        };
        messages.push(message);
        messages.extend(
            outcome
                .issues
                .iter()
                .map(|issue| format!("{}: {issue}", outcome.provider)),
        );
    }
    if let pluto_engine::models::CacheWriteStatus::SessionOnly(reason) = &report.cache_write {
        messages.push(format!(
            "Model catalog updated for this session; could not save: {reason}"
        ));
    }
    if let MetadataStatus::Degraded(reason) = &report.metadata {
        messages.push(format!("Model metadata enrichment degraded: {reason}"));
    }
    messages
}

/// Convert `/diff` outcomes into the same transcript content used by live
/// tool results. The synthetic `diff` name lets the existing tool renderer
/// supply its path and colored mutation layout.
pub(crate) fn diff_content(outcomes: Vec<DiffOutcome>) -> Vec<LiveContent> {
    if outcomes.is_empty() {
        return vec![LiveContent::Notice(
            "No workspace changes this session.".to_string(),
        )];
    }
    if outcomes.len() == 1
        && let DiffOutcome::Error { path, error, .. } = &outcomes[0]
        && *error == DiffError::NotTracked
    {
        return vec![LiveContent::Notice(format!(
            "No changes for {path} in this session"
        ))];
    }

    outcomes
        .into_iter()
        .map(|outcome| match outcome {
            DiffOutcome::Rendered {
                path,
                operation,
                diff,
            } => {
                let report = serde_json::json!({
                    "operation": operation.report_operation(),
                    "path": path.clone(),
                    "lines_added": diff.lines_added,
                    "lines_removed": diff.lines_removed,
                    "diff": diff.text,
                    "diff_truncated": diff.truncated,
                })
                .to_string();
                LiveContent::ToolComplete {
                    name: "diff".to_string(),
                    args: path,
                    output: report,
                    status: ToolStatus::Ok,
                }
            }
            DiffOutcome::Error { path, error } => LiveContent::ToolComplete {
                name: "diff".to_string(),
                args: path.clone(),
                output: format!("{path}: {error}"),
                status: ToolStatus::Err,
            },
        })
        .collect()
}

pub(crate) fn format_agent_transition(transition: &pluto_engine::agent::AgentTransition) -> String {
    fn tools(tools: &[String]) -> String {
        if tools.is_empty() {
            "(none)".to_string()
        } else {
            tools.join(", ")
        }
    }
    format!(
        "Agent changed from {} (tools: {}) to {} (tools: {})",
        transition.before.agent,
        tools(&transition.before.tools),
        transition.after.agent,
        tools(&transition.after.tools),
    )
}

#[cfg(test)]
mod tests {
    use super::{diff_content, format_agent_transition, refresh_messages};
    use pluto_engine::agent::{AgentCapabilitySnapshot, AgentTransition};
    use pluto_engine::models::{
        CacheWriteStatus, MetadataStatus, ModelsFile, ProviderFailureKind, ProviderOutcome,
        ProviderRefreshStatus, RefreshReason, RefreshReport,
    };
    use pluto_engine::tools::{DiffError, DiffOutcome};

    #[test]
    fn empty_and_untracked_diff_outcomes_are_user_facing_notices() {
        assert!(matches!(
            diff_content(Vec::new()).as_slice(),
            [super::LiveContent::Notice(message)] if message == "No workspace changes this session."
        ));

        let content = diff_content(vec![DiffOutcome::Error {
            path: "src/lib.rs".to_string(),
            error: DiffError::NotTracked,
        }]);
        assert!(matches!(
            content.as_slice(),
            [super::LiveContent::Notice(message)] if message == "No changes for src/lib.rs in this session"
        ));
    }

    #[test]
    fn startup_refresh_is_quiet_but_explicit_refresh_reports_outcomes() {
        let outcome = ProviderOutcome {
            provider: "openrouter".to_string(),
            status: ProviderRefreshStatus::Failed {
                kind: ProviderFailureKind::Provider,
                reason: "timed out".to_string(),
                cached_models: 2,
            },
            issues: Vec::new(),
        };
        let report = RefreshReport {
            cache: ModelsFile::default(),
            outcomes: vec![outcome],
            metadata: MetadataStatus::Fresh,
            cache_write: CacheWriteStatus::Saved,
            generation: 0,
            reason: RefreshReason::Startup,
        };
        assert!(refresh_messages(&report).is_empty());

        let explicit = RefreshReport {
            reason: RefreshReason::Command,
            ..report
        };
        assert_eq!(
            refresh_messages(&explicit),
            vec!["openrouter: refresh failed: timed out; 2 cached models remain available"]
        );
    }

    #[test]
    fn agent_transition_mentions_empty_tool_sets_explicitly() {
        let transition = AgentTransition::new(
            AgentCapabilitySnapshot::new("plan", Vec::new()),
            AgentCapabilitySnapshot::new("build", vec!["bash".to_string()]),
        );
        assert_eq!(
            format_agent_transition(&transition),
            "Agent changed from plan (tools: (none)) to build (tools: bash)"
        );
    }
}
