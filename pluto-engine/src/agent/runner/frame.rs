//! Measures a request's fixed overhead and decides whether it fits the model
//! window.

use thiserror::Error;

use super::AgentRunner;
use crate::access::PromptExternalAccess;
use crate::agent::protocol::AgentCapabilitySnapshot;
use crate::agent::spec::Agent;
use crate::agent::{AgentError, Result, ToolFilter};
use crate::config::CompactionMode;
use crate::context::{
    AutomaticBudgetSizing, BYTES_PER_TOKEN, MIN_AUTOMATIC_HISTORY_BYTES, ResolvedHistoryBudget,
    SystemMessageSupplement, build_system_message, estimate_max_history_bytes, plain_message_bytes,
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
        self.request_frame_with(spec, &spec.allowed_tools(), plan, mode)
    }

    fn request_frame_with(
        &self,
        spec: &dyn Agent,
        tools: &ToolFilter,
        plan: Option<&str>,
        mode: CompactionMode,
    ) -> std::result::Result<RequestFrame, FrameError> {
        let view = FilteredToolView::new(&self.tools, tools);
        let schemas = view.schemas();
        let instructions = self.prompt_snapshot.instructions_block.as_deref();
        let skills = view
            .contains(LOAD_SKILL_TOOL_NAME)
            .then(|| {
                let read_files = view.contains(READ_SKILL_FILE_TOOL_NAME);
                catalog_block(&self.prompt_snapshot.skills, read_files)
            })
            .flatten();
        let capabilities = AgentCapabilitySnapshot::new(
            spec.name(),
            view.request_tool_names().map(str::to_string).collect(),
        );
        let on_demand_mcp_tools = view.on_demand_mcp_tools();
        let system_message = build_system_message(
            spec.system_prompt(),
            self.execution_context.workspace_root(),
            self.execution_context.read_roots(),
            &capabilities,
            PromptExternalAccess::from(self.execution_context.external_access()),
            SystemMessageSupplement {
                instructions_block: instructions,
                skills_block: skills.as_deref(),
                on_demand_mcp_tools: &on_demand_mcp_tools,
            },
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

    /// How many bytes of definitions can be added without making a selection
    /// that fits one that does not. It is measured for an agent that may use
    /// every tool, because the user can switch to one.
    ///
    /// At least half of the history stays, and at most a quarter of the window
    /// is given away.
    pub(super) fn room_for_more_tools(&self) -> usize {
        let spec = self.spec();
        let (context_tokens, max_output_tokens) = spec.automatic_budget_inputs();
        let history = self
            .request_frame_with(
                spec.as_ref(),
                &ToolFilter::All,
                None,
                CompactionMode::default(),
            )
            .ok()
            .and_then(|frame| {
                estimate_max_history_bytes(context_tokens, max_output_tokens, frame.overhead_bytes)
            })
            .unwrap_or(0);
        let kept = match spec.resolved_history_budget() {
            ResolvedHistoryBudget::Explicit(requested) => requested,
            ResolvedHistoryBudget::Automatic => history.div_ceil(2),
        };
        // Less than this fits no request, whatever budget the user asks for.
        let kept = kept.max(MIN_AUTOMATIC_HISTORY_BYTES);
        let window = (context_tokens as usize).saturating_mul(BYTES_PER_TOKEN);
        // The overhead is rounded up to whole tokens.
        history
            .saturating_sub(kept.saturating_add(BYTES_PER_TOKEN))
            .min(window / 4)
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use tokio::sync::mpsc;

    use super::*;
    use crate::agent::PromptTurnBudget;
    use crate::history::History;
    use crate::registry::{Named, Registry};
    use crate::tools::{ExecutionContext, ExecutionGrant, Tool, ToolOutput, build_registry};

    #[derive(Debug, Clone)]
    struct SizedAgent {
        prompt: String,
        tools: ToolFilter,
        window: u32,
        explicit: Option<usize>,
    }

    impl Agent for SizedAgent {
        fn name(&self) -> &str {
            "sized"
        }

        fn provider_id(&self) -> &str {
            "mock"
        }

        fn system_prompt(&self) -> &str {
            &self.prompt
        }

        fn allowed_tools(&self) -> ToolFilter {
            self.tools.clone()
        }

        fn prompt_turn_budget(&self) -> PromptTurnBudget {
            PromptTurnBudget::default()
        }

        fn resolved_history_budget(&self) -> ResolvedHistoryBudget {
            self.explicit.map_or(
                ResolvedHistoryBudget::Automatic,
                ResolvedHistoryBudget::Explicit,
            )
        }

        fn automatic_budget_inputs(&self) -> (u32, Option<u32>) {
            (self.window, None)
        }
    }

    #[derive(Debug)]
    struct Padding(String);

    impl Named for Padding {
        fn name(&self) -> &str {
            "padding"
        }
    }

    #[async_trait]
    impl Tool for Padding {
        fn description(&self) -> &str {
            &self.0
        }

        fn schema(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object" })
        }

        async fn execute(
            &self,
            _raw_args: &str,
            _ctx: &ExecutionContext,
            _grant: ExecutionGrant,
        ) -> crate::tools::Result<ToolOutput> {
            unreachable!("nothing calls it")
        }
    }

    fn runner(history: &Arc<History>, agent: &SizedAgent, padding: Option<usize>) -> AgentRunner {
        let mut tools = build_registry();
        if let Some(bytes) = padding {
            tools.add(Arc::new(Padding("x".repeat(bytes))));
        }
        AgentRunner::new(
            Arc::clone(history),
            Registry::new(),
            tools,
            ExecutionContext::with_test_policy(std::env::temp_dir()),
            mpsc::channel(1).0,
            mpsc::channel(1).0,
            Arc::new(agent.clone()),
        )
    }

    /// The overhead and the room for history if the agent may use every tool,
    /// or `None` if a request does not fit.
    fn sizes(runner: &AgentRunner) -> Option<(usize, usize)> {
        let spec = runner.spec();
        let mode = CompactionMode::default();
        let frame = runner.request_frame_with(spec.as_ref(), &ToolFilter::All, None, mode);
        let overhead = frame.ok()?.overhead_bytes;
        let (window, output) = spec.automatic_budget_inputs();
        let history = estimate_max_history_bytes(window, output, overhead)?;
        Some((overhead, history))
    }

    #[tokio::test]
    async fn tools_that_fill_the_room_leave_every_agent_usable() {
        let history = Arc::new(History::in_memory().await.unwrap());
        let mut agent = SizedAgent {
            prompt: String::new(),
            tools: ToolFilter::All,
            window: 200_000,
            explicit: None,
        };
        let overhead = |padding| sizes(&runner(&history, &agent, padding)).unwrap().0;
        let smallest = overhead(Some(0)) - overhead(None);
        let (mut automatic, mut explicit) = (0, 0);

        // The length of the prompt moves the overhead across whole tokens.
        for prompt in 0..BYTES_PER_TOKEN {
            agent.prompt = "p".repeat(prompt);
            for window in (6_000..=24_000).step_by(1_000).chain([200_000]) {
                agent.window = window;
                agent.explicit = None;
                let most = sizes(&runner(&history, &agent, None)).map(|(_, history)| history);
                let budgets = most.map(|most| [most, most - 1_001, most / 2 + 1]);
                let budgets = budgets.into_iter().flatten().map(Some);
                for (budget, tools) in budgets
                    .chain([None])
                    .flat_map(|budget| [(budget, ToolFilter::All), (budget, ToolFilter::None)])
                {
                    agent.explicit = budget;
                    agent.tools = tools;
                    let room = runner(&history, &agent, None).room_for_more_tools();
                    let Some(most) = most else {
                        assert_eq!(room, 0, "{agent:?}");
                        continue;
                    };
                    assert!(room <= window as usize * BYTES_PER_TOKEN / 4, "{agent:?}");
                    let Some(padding) = room.checked_sub(smallest) else {
                        continue;
                    };
                    let left = sizes(&runner(&history, &agent, Some(padding)));
                    let (_, left) = left.unwrap_or_else(|| panic!("{room} is too much: {agent:?}"));
                    assert!(left >= budget.unwrap_or(most / 2), "{left}: {agent:?}");
                    match budget {
                        Some(_) => explicit += 1,
                        None => automatic += 1,
                    }
                }
            }
        }
        assert!(automatic > 50 && explicit > 50, "{automatic} {explicit}");
    }
}
