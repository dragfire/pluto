//! Measures a request's fixed overhead and decides whether it fits the model
//! window.

use thiserror::Error;

use super::AgentRunner;
use super::selection::snapshot_of;
use crate::access::PromptExternalAccess;
use crate::agent::spec::Agent;
use crate::agent::{AgentError, Result};
use crate::config::CompactionMode;
use crate::context::{
    AutomaticBudgetSizing, BYTES_PER_TOKEN, MIN_AUTOMATIC_HISTORY_BYTES, ResolvedHistoryBudget,
    build_system_message, estimate_max_history_bytes, plain_message_bytes,
};
use crate::skills::{LOAD_SKILL_TOOL_NAME, READ_SKILL_FILE_TOOL_NAME, catalog_block};
use crate::tools::FilteredToolView;

/// The parts of a request that trimming cannot shrink, and the history bound
/// that was admitted beside them.
#[derive(Debug)]
pub(super) struct RequestFrame {
    pub(super) schemas: Vec<serde_json::Value>,
    pub(super) system_message: String,
    pub(super) system_bytes: usize,
    pub(super) schema_bytes: usize,
    pub(super) plan_bytes: usize,
    pub(super) overhead_bytes: usize,
    pub(super) bound: HistoryBound,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum HistoryBound {
    Explicit(usize),
    Automatic(AutomaticBudgetSizing),
    /// An automatic budget with compaction off.
    Unbounded,
}

#[derive(Debug, Error)]
pub(super) enum FrameError {
    #[error("{0}")]
    Oversized(String),
    #[error("unable to size tool schemas: {0}")]
    UnsizedSchemas(#[source] serde_json::Error),
}

impl From<FrameError> for AgentError {
    fn from(error: FrameError) -> Self {
        Self::Configuration(error.to_string())
    }
}

impl AgentRunner {
    pub(super) fn request_frame(
        &self,
        spec: &dyn Agent,
        plan: Option<&str>,
        mode: CompactionMode,
    ) -> std::result::Result<RequestFrame, FrameError> {
        let view = FilteredToolView::new(&self.tools, &spec.allowed_tools());
        let schemas = view.schemas();
        let instructions = self.prompt_snapshot.instructions_block.as_deref();
        let skills = view
            .contains(LOAD_SKILL_TOOL_NAME)
            .then(|| {
                let read_files = view.contains(READ_SKILL_FILE_TOOL_NAME);
                catalog_block(&self.prompt_snapshot.skills, read_files)
            })
            .flatten();
        let system_message = build_system_message(
            spec.system_prompt(),
            self.execution_context.workspace_root(),
            self.execution_context.read_roots(),
            &snapshot_of(spec.name(), &view),
            instructions,
            skills.as_deref(),
            PromptExternalAccess::from(self.execution_context.external_access()),
        );
        let instruction_bytes = instructions.map_or(0, str::len);
        let skill_bytes = skills.as_deref().map_or(0, str::len);
        let system_bytes = plain_message_bytes(&system_message);
        let schema_bytes = serde_json::to_vec(&schemas)
            .map_err(FrameError::UnsizedSchemas)?
            .len();
        let plan_bytes = plan.map_or(0, plain_message_bytes);
        let overhead_bytes = system_bytes
            .saturating_add(schema_bytes)
            .saturating_add(plan_bytes);

        let (context_tokens, max_output_tokens) = spec.automatic_budget_inputs();
        let overflow = |reason: String, remedy: String| {
            let instruction_remedy = if instruction_bytes > 0 {
                " Or shorten the AGENTS.md files, or lower the [instructions] caps."
            } else {
                ""
            };
            let (skill_size, skill_remedy) = if skill_bytes > 0 {
                (
                    format!("skill list {skill_bytes}, "),
                    " Or leave load_skill out of the agent's tools, or remove skills or shorten \
                     their descriptions.",
                )
            } else {
                (String::new(), "")
            };
            FrameError::Oversized(format!(
                "agent '{}' does not fit the estimated model context window of {context_tokens} \
                 tokens: {reason}. Estimated bytes: base prompt {}, repository instructions \
                 {instruction_bytes}, {skill_size}system message {system_bytes}, tool schemas \
                 {schema_bytes}, plan {plan_bytes}. {remedy}{instruction_remedy}{skill_remedy} All \
                 sizes are estimates at {BYTES_PER_TOKEN} bytes per token; the provider's count \
                 may differ.",
                spec.name(),
                spec.system_prompt().len(),
            ))
        };
        let no_room = format!(
            "less than {MIN_AUTOMATIC_HISTORY_BYTES} bytes would remain for history after the \
             output reserve and request overhead"
        );
        let shrink = "Use a model with a larger context window (or correct the configured \
                      context limit), or shorten the agent's prompt, tool list, or plan."
            .to_string();
        let bound = match spec.resolved_history_budget() {
            ResolvedHistoryBudget::Explicit(requested) => {
                let Some(cap) =
                    estimate_max_history_bytes(context_tokens, max_output_tokens, overhead_bytes)
                else {
                    return Err(overflow(
                        format!(
                            "max_history_bytes = {requested} cannot be honored because {no_room}"
                        ),
                        shrink,
                    ));
                };
                if requested > cap {
                    return Err(overflow(
                        format!(
                            "max_history_bytes = {requested} exceeds the estimated cap of {cap} bytes"
                        ),
                        format!(
                            "Lower max_history_bytes to {cap} or less, remove it for automatic \
                             sizing, or use a model with a larger context window."
                        ),
                    ));
                }
                HistoryBound::Explicit(requested)
            }
            ResolvedHistoryBudget::Automatic if mode.bounds_history() => {
                ResolvedHistoryBudget::automatic_sizing(
                    context_tokens,
                    max_output_tokens,
                    system_bytes,
                    schema_bytes,
                    plan_bytes,
                )
                .map(HistoryBound::Automatic)
                .ok_or_else(|| overflow(no_room, shrink))?
            }
            ResolvedHistoryBudget::Automatic => HistoryBound::Unbounded,
        };

        Ok(RequestFrame {
            schemas,
            system_message,
            system_bytes,
            schema_bytes,
            plan_bytes,
            overhead_bytes,
            bound,
        })
    }

    /// Reject a switch from a selection that fits to one whose first request,
    /// before any plan, could not.
    ///
    /// Agent and model change one at a time. When the active pair is already
    /// oversized, the only way to a pair that fits may pass through another
    /// that does not, so that step is allowed; the check before each request
    /// still stops it from being sent.
    pub(super) fn check_switch(&self, target: &dyn Agent) -> Result<()> {
        match self.request_frame(target, None, self.compaction_mode()) {
            Ok(_) => Ok(()),
            Err(FrameError::Oversized(reason)) if self.active_request_overflow()?.is_some() => {
                tracing::warn!(%reason, "switching between selections that do not fit");
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Why the active selection's first request cannot fit, if it cannot.
    pub(crate) fn active_request_overflow(&self) -> Result<Option<String>> {
        match self.request_frame(self.spec().as_ref(), None, self.compaction_mode()) {
            Ok(_) => Ok(None),
            Err(FrameError::Oversized(reason)) => Ok(Some(reason)),
            Err(error @ FrameError::UnsizedSchemas(_)) => Err(error.into()),
        }
    }
}
