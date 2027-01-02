use serde::{Deserialize, Serialize};

use super::budget::PromptTurnBudget;
use super::tool_pattern::{ExactToolName, ToolFilterError, ToolPattern};
use super::{DEFAULT_MAX_HISTORY_BYTES, ResolvedHistoryBudget};
use crate::tools::background::is_bash_companion_tool;
use crate::tools::bash::BASH_TOOL_NAME;
use crate::tools::{Tool, ToolOrigin, ToolRegistry};

// ---------------------------------------------------------------------------
// Agent behavior specification (trait + TOML adapter)
// ---------------------------------------------------------------------------

/// Filter controlling which tools an agent is allowed to use.
///
/// TOML representation:
/// ```toml
/// tools = "all"           # All
/// tools = "none"          # None
/// tools = ["read_file"]   # Subset
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ToolFilter {
    /// Agent may use all registered tools.
    #[default]
    All,
    /// Agent may use only the tools these patterns match.
    Subset(Vec<ToolPattern>),
    /// Agent may not use any tools.
    None,
}

impl ToolFilter {
    /// Parse a tool list as an agent definition writes it.
    pub fn subset<S: AsRef<str>>(
        patterns: impl IntoIterator<Item = S>,
    ) -> std::result::Result<Self, ToolFilterError> {
        patterns
            .into_iter()
            .map(|pattern| pattern.as_ref().parse())
            .collect::<std::result::Result<_, _>>()
            .map(Self::Subset)
    }

    /// Whether an agent with this filter has `tool`.
    pub fn admits(&self, tool: &dyn Tool) -> bool {
        if matches!(tool.origin(), ToolOrigin::McpToolLoadingHelper) {
            return false;
        }
        self.matches(tool.name(), &tool.origin())
    }

    /// Whether an agent may use `tool`, with MCP helpers admitted only when
    /// this filter also admits a registered MCP tool.
    pub(crate) fn admits_registered(&self, registry: &ToolRegistry, tool: &dyn Tool) -> bool {
        if matches!(tool.origin(), ToolOrigin::McpToolLoadingHelper) {
            return registry.values().any(|candidate| {
                matches!(candidate.origin(), ToolOrigin::Namespace(_))
                    && self.admits(candidate.as_ref())
            });
        }
        self.admits(tool)
    }

    /// Whether an agent with this filter may call `name`.
    ///
    /// A name missing from `registry` has no origin, so no wildcard matches it.
    /// One that `"all"` or an exact entry covers is admitted, and the call then
    /// fails as an unknown tool, which the model can recover from.
    pub fn admits_call(&self, registry: &ToolRegistry, name: &str) -> bool {
        match registry.get(name) {
            Some(tool) => self.admits_registered(registry, tool.as_ref()),
            None => self.matches(name, &ToolOrigin::Native),
        }
    }

    /// Private because a name alone cannot answer a namespace wildcard.
    ///
    /// `"bash"` also permits its background-job companions: shell access already
    /// subsumes reading or stopping the caller's processes.
    fn matches(&self, name: &str, origin: &ToolOrigin) -> bool {
        match self {
            ToolFilter::All => true,
            ToolFilter::None => false,
            ToolFilter::Subset(patterns) => {
                let listed = |name| patterns.iter().any(|pattern| pattern.matches(name, origin));
                listed(name) || (is_bash_companion_tool(name) && listed(BASH_TOOL_NAME))
            }
        }
    }
}

/// A `tools` value whose patterns are not parsed yet, for a caller that reports
/// a [`ToolFilterError`] itself instead of through a deserializer.
#[derive(Debug, Default)]
pub(crate) enum AuthoredToolFilter {
    #[default]
    All,
    None,
    List(Vec<String>),
}

impl TryFrom<AuthoredToolFilter> for ToolFilter {
    type Error = ToolFilterError;

    fn try_from(authored: AuthoredToolFilter) -> std::result::Result<Self, Self::Error> {
        match authored {
            AuthoredToolFilter::All => Ok(Self::All),
            AuthoredToolFilter::None => Ok(Self::None),
            AuthoredToolFilter::List(patterns) => Self::subset(patterns),
        }
    }
}

impl Serialize for ToolFilter {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            ToolFilter::All => serializer.serialize_str("all"),
            ToolFilter::None => serializer.serialize_str("none"),
            ToolFilter::Subset(patterns) => {
                serializer.collect_seq(patterns.iter().map(ToolPattern::to_string))
            }
        }
    }
}

impl<'de> Deserialize<'de> for ToolFilter {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        AuthoredToolFilter::deserialize(deserializer)?
            .try_into()
            .map_err(serde::de::Error::custom)
    }
}

impl<'de> Deserialize<'de> for AuthoredToolFilter {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de;

        struct ToolFilterVisitor;

        impl<'de> de::Visitor<'de> for ToolFilterVisitor {
            type Value = AuthoredToolFilter;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str(r#"a string ("all" or "none") or a list of tool names"#)
            }

            fn visit_str<E>(self, value: &str) -> std::result::Result<Self::Value, E>
            where
                E: de::Error,
            {
                match value {
                    "all" => Ok(AuthoredToolFilter::All),
                    "none" => Ok(AuthoredToolFilter::None),
                    _ => Err(de::Error::custom(format!(
                        r#"unknown tool filter "{value}", expected "all" or "none" or a list of tool names"#
                    ))),
                }
            }

            fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: de::SeqAccess<'de>,
            {
                let mut names = Vec::new();
                while let Some(name) = seq.next_element::<String>()? {
                    names.push(name);
                }
                Ok(AuthoredToolFilter::List(names))
            }
        }

        deserializer.deserialize_any(ToolFilterVisitor)
    }
}

/// The behavior interface for an agent. Defines *what* the agent does
/// (system prompt, which LLM, which tools, prompt turn budget) — not *how* it runs
/// (that's `AgentRunner`'s job).
///
/// `AgentSpec` is the TOML-configurable adapter. Users who need custom
/// logic (e.g. dynamic tool selection) can implement this trait directly.
pub trait Agent: Send + Sync + std::fmt::Debug {
    /// Unique name for this agent type (e.g. "build", "plan", "custom-reviewer").
    fn name(&self) -> &str;

    /// Which LLM provider to use (must match a key in `LlmProviderRegistry`).
    fn provider_id(&self) -> &str;

    /// System prompt injected as the first message in every LLM call.
    fn system_prompt(&self) -> &str;

    /// Which tools this agent is allowed to use.
    fn allowed_tools(&self) -> ToolFilter;

    /// Resource limits for one prompt turn (one accepted prompt and everything
    /// it causes).
    ///
    /// Read per prompt turn rather than cached at boot: an agent swapped in
    /// mid-session brings its own budget, and a cached limit would run the new
    /// agent under the old one's.
    fn prompt_turn_budget(&self) -> PromptTurnBudget;

    /// Approximate ceiling on conversation bytes per request. Defaulted so an
    /// agent that predates history trimming still gets a bounded prompt rather
    /// than one that grows until the provider silently truncates the task.
    ///
    /// Implementors serving a known model should size this with
    /// [`ResolvedHistoryBudget::automatic_bytes`] instead of accepting the default: the default is
    /// a floor for "window unknown", and leaving a large-window model on it
    /// throws away most of the conversation on every call.
    fn max_history_bytes(&self) -> usize {
        DEFAULT_MAX_HISTORY_BYTES
    }

    /// Preserve whether the limit came from an agent or runtime model sizing.
    /// Existing custom implementations remain explicit by default.
    fn resolved_history_budget(&self) -> ResolvedHistoryBudget {
        ResolvedHistoryBudget::Explicit(self.max_history_bytes())
    }

    /// The serving model's context window in tokens, and its maximum output
    /// when known. Automatic budgets are sized from these, and every budget is
    /// checked against them before a request.
    fn automatic_budget_inputs(&self) -> (u32, Option<u32>);
}

/// Reserved agent names — users cannot define agents with these names in TOML.
/// They come pre-configured as built-in `AgentSpec` defaults.
pub const RESERVED_AGENTS: &[&str] = &["build", "plan"];

/// A TOML-configurable agent spec. Implements the `Agent` trait.
///
/// ```toml
/// [[agents]]
/// name = "custom-reviewer"
/// provider = "claude"
/// system_prompt = "You are a code reviewer..."
/// tools = ["read_file"]
///
/// [agents.budget]
/// max_model_requests = 400
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentSpec {
    pub name: String,
    pub provider: String,
    pub system_prompt: String,
    #[serde(default = "ToolFilter::default")]
    pub tools: ToolFilter,
    /// Per-prompt-turn resource limits. Defaulted as a whole *and* per field, so
    /// omitting the table entirely and overriding a single dimension are both
    /// valid.
    #[serde(default)]
    pub budget: PromptTurnBudget,
    /// Conversation bytes per request, or `None` to size it from the serving
    /// model's context window.
    ///
    /// Optional rather than defaulted because the two states are not the same
    /// decision: a number here is a deliberate cap the caller wants honoured,
    /// while `None` means "nobody said", which is what lets the bootstrap derive
    /// a budget from the model's declared window ([`ResolvedHistoryBudget::automatic_bytes`]). A
    /// serde default collapsed both into one value, and every large-window model
    /// silently ran on the small-model floor.
    #[serde(default)]
    pub max_history_bytes: Option<usize>,
}

impl Agent for AgentSpec {
    fn name(&self) -> &str {
        &self.name
    }

    fn provider_id(&self) -> &str {
        &self.provider
    }

    fn system_prompt(&self) -> &str {
        &self.system_prompt
    }

    fn allowed_tools(&self) -> ToolFilter {
        self.tools.clone()
    }

    fn prompt_turn_budget(&self) -> PromptTurnBudget {
        self.budget
    }

    fn max_history_bytes(&self) -> usize {
        self.max_history_bytes.unwrap_or(DEFAULT_MAX_HISTORY_BYTES)
    }

    fn resolved_history_budget(&self) -> ResolvedHistoryBudget {
        self.max_history_bytes.map_or(
            ResolvedHistoryBudget::Automatic,
            ResolvedHistoryBudget::Explicit,
        )
    }

    /// Direct `AgentSpec` runners have no catalog resolver; runtime-resolved
    /// agents replace this with catalog or configured metadata.
    fn automatic_budget_inputs(&self) -> (u32, Option<u32>) {
        (200_000, None)
    }
}

impl AgentSpec {
    /// Guidance shared by the built-in coding agent and headless runs.
    ///
    /// This belongs in the system prompt rather than in a budget heuristic:
    /// the runner can observe whether calls were batched only after the model
    /// has already spent the request, while the model knows which calls are
    /// independent when it is composing the response.
    pub const TOOL_BATCHING_GUIDANCE: &'static str = "When several tool calls are independent, issue them together in one response so Pluto can run them as a batch; keep calls separate only when a later call depends on an earlier result.";

    /// Built-in "build" agent — general-purpose coding agent with all tools.
    ///
    /// Unpinned (`provider` empty), like any other agent that did not name one:
    /// [`AgentCatalog::resolve`](super::AgentCatalog::resolve) substitutes the
    /// active model, and it substitutes on *emptiness*. A literal placeholder
    /// such as `"openrouter"` here is therefore not a placeholder at all — it
    /// survives resolution and reaches the provider registry as a real lookup,
    /// failing every session with `unknown provider: openrouter`.
    pub fn build() -> Self {
        Self {
            name: "build".to_string(),
            provider: String::new(),
            system_prompt: format!(
                "You are an expert software engineer. Inspect the workspace, use the available tools when needed, and make precise, production-grade changes. {}",
                Self::TOOL_BATCHING_GUIDANCE
            ),
            tools: ToolFilter::All,
            budget: PromptTurnBudget::default(),
            max_history_bytes: None,
        }
    }

    /// Built-in "plan" agent — repository inspection without mutation.
    /// Unpinned for the same reason as [`AgentSpec::build`].
    pub fn plan() -> Self {
        const TOOLS: [ExactToolName; 4] = [
            ExactToolName::literal("read_file"),
            ExactToolName::literal("list_directory"),
            ExactToolName::literal("search_files"),
            ExactToolName::literal("recall_result"),
        ];
        Self {
            name: "plan".to_string(),
            provider: String::new(),
            system_prompt: format!(
                "You are a software architecture planner. Analyze the request and produce a concrete implementation plan without modifying the workspace. Your final response must end with an H2 section exactly titled `## Implementation Plan`. Put the complete, decision-ready plan in that section, and include nothing after it. Do not use that handoff format for intermediate responses; finalize the plan only when it is complete. {}",
                Self::TOOL_BATCHING_GUIDANCE
            ),
            tools: ToolFilter::Subset(TOOLS.map(ToolPattern::Exact).to_vec()),
            budget: PromptTurnBudget::default(),
            max_history_bytes: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_agents_explain_when_to_batch_tool_calls() {
        for prompt in [
            AgentSpec::build().system_prompt,
            AgentSpec::plan().system_prompt,
        ] {
            assert!(prompt.contains(AgentSpec::TOOL_BATCHING_GUIDANCE));
        }
    }

    #[test]
    fn a_filter_reads_back_as_it_was_written() {
        for authored in [
            r#""all""#,
            r#""none""#,
            "[]",
            r#"["read_file","bash","read_file"]"#,
            r#"["mcp__github__admin__*","mcp__github__echo","mcp__a__*"]"#,
        ] {
            let filter: ToolFilter = serde_json::from_str(authored).unwrap();
            let written = serde_json::to_string(&filter).unwrap();
            assert_eq!(written, authored);
            assert_eq!(
                serde_json::from_str::<ToolFilter>(&written).unwrap(),
                filter
            );
        }
    }

    #[test]
    fn a_bad_pattern_fails_deserialization_and_is_quoted() {
        for pattern in ["*", "read_*", "mcp__*", "mcp____*"] {
            let error =
                serde_json::from_value::<ToolFilter>(serde_json::json!(["read_file", pattern]))
                    .unwrap_err()
                    .to_string();
            assert!(error.contains(&format!("`{pattern}`")), "{error}");
        }
    }
}
