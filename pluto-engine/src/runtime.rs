//! Construction of a runnable agent from validated engine configuration.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use thiserror::Error;
use tokio::sync::mpsc;

use crate::agent::{
    Agent, AgentCatalog, AgentCatalogError, AgentError, AgentEvent, AgentInput, AgentRunner,
    AgentSelection, AgentSpec, PromptTurnBudget, SpecResolver,
};
use crate::agent::{ResolvedHistoryBudget, ToolFilter};
use crate::config::CompactionMode;
use crate::config::{EngineConfig, ModelCapability, ModelDescriptor, ReasoningEffort};
use crate::credentials::Credentials;
use crate::history::History;
use crate::providers::{self, ProviderError};
use crate::tools::{self, ApprovalPolicy, ExecutionContext, ExecutionPolicy, ExternalRunnerConfig};

const DEFAULT_CONTEXT_TOKENS: u32 = 200_000;

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("unable to build providers: {0}")]
    Provider(#[from] ProviderError),
    #[error("invalid runtime policy: {0}")]
    Policy(#[source] anyhow::Error),
    #[error("unable to resolve agent catalog entry: {0}")]
    Catalog(#[from] AgentCatalogError),
    #[error("unable to resolve agent: {0}")]
    Agent(#[from] AgentError),
}

pub type Result<T> = std::result::Result<T, RuntimeError>;

/// Host-owned choices needed to construct an agent runtime.
#[derive(Debug)]
pub struct RuntimeOptions {
    history: Arc<History>,
    workspace: PathBuf,
    catalog: Arc<AgentCatalog>,
    active_agent: String,
    active_model: String,
    context_limit: Option<u32>,
    auto_approve: bool,
    offline: bool,
    /// The merged catalog this runtime selects from — synced entries overlaid
    /// with the configured ones. Supplied by the host rather than derived
    /// here, because reading the cache means knowing where it lives, and the
    /// engine does not own paths.
    models: BTreeMap<String, ModelDescriptor>,
    /// Provider API keys from `~/.pluto/credentials.toml`. Supplied by the
    /// host for the same reason as `models`: the engine does not own paths.
    credentials: Credentials,
    compaction_mode: CompactionMode,
}

impl RuntimeOptions {
    pub fn new(
        history: Arc<History>,
        workspace: impl Into<PathBuf>,
        catalog: Arc<AgentCatalog>,
        active_agent: impl Into<String>,
        active_model: impl Into<String>,
    ) -> Self {
        Self {
            history,
            workspace: workspace.into(),
            catalog,
            active_agent: active_agent.into(),
            active_model: active_model.into(),
            context_limit: None,
            auto_approve: false,
            offline: false,
            models: BTreeMap::new(),
            credentials: Credentials::default(),
            compaction_mode: CompactionMode::Auto,
        }
    }

    /// Supply the merged model catalog. Without it the runtime knows only the
    /// providers' bare models, which is the pre-sync state.
    pub fn with_models(mut self, models: BTreeMap<String, ModelDescriptor>) -> Self {
        self.models = models;
        self
    }

    /// Supply stored provider credentials. Without them only the environment
    /// and any inline `api_key` are consulted.
    pub fn with_credentials(mut self, credentials: Credentials) -> Self {
        self.credentials = credentials;
        self
    }

    pub fn with_context_limit(mut self, context_limit: Option<u32>) -> Self {
        self.context_limit = context_limit;
        self
    }

    pub fn with_auto_approve(mut self, auto_approve: bool) -> Self {
        self.auto_approve = auto_approve;
        self
    }

    pub fn with_compaction_mode(mut self, mode: CompactionMode) -> Self {
        self.compaction_mode = mode;
        self
    }

    /// Builds runner wiring without live providers for deterministic fixture playback.
    pub fn without_providers(mut self) -> Self {
        self.offline = true;
        self
    }
}

/// Fully wired runtime parts. The host owns task spawning and shutdown policy.
pub struct RuntimeParts {
    pub runner: Arc<AgentRunner>,
    pub event_rx: mpsc::Receiver<AgentEvent>,
    pub input_rx: mpsc::Receiver<AgentInput>,
    pub context_tokens: u32,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub auto_approve: bool,
    pub compaction_mode: CompactionMode,
}

/// Non-interactive runtime inputs that are not sourced from the model catalog.
#[derive(Debug)]
pub struct HeadlessOptions {
    history: Arc<History>,
    workspace: PathBuf,
    provider_id: String,
    model: String,
    base_url: String,
    api_key: String,
    api_key_env: String,
    budget: PromptTurnBudget,
    command_timeout: Duration,
    max_output_bytes: usize,
    max_file_bytes: usize,
    approval: ApprovalPolicy,
    sandbox_runner: Option<ExternalRunnerConfig>,
}

impl HeadlessOptions {
    pub fn new(
        history: Arc<History>,
        workspace: impl Into<PathBuf>,
        provider_id: impl Into<String>,
        model: impl Into<String>,
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        api_key_env: impl Into<String>,
    ) -> Self {
        Self {
            history,
            workspace: workspace.into(),
            provider_id: provider_id.into(),
            model: model.into(),
            base_url: base_url.into(),
            api_key: api_key.into(),
            api_key_env: api_key_env.into(),
            budget: PromptTurnBudget::default(),
            command_timeout: Duration::from_secs(30),
            max_output_bytes: 4 * 1024,
            max_file_bytes: 1024 * 1024,
            approval: ApprovalPolicy::Ask,
            sandbox_runner: None,
        }
    }

    /// Per-prompt-turn resource limits.
    ///
    /// Deliberately separate from [`with_tool_limits`](Self::with_tool_limits):
    /// prompt turn policy ("how much work may this prompt cause") and per-command
    /// resource caps ("how long may one shell command run") are set by
    /// different people for different reasons, and the single `with_limits`
    /// they used to share invited passing one when you meant the other.
    pub fn with_prompt_turn_budget(mut self, budget: PromptTurnBudget) -> Self {
        self.budget = budget;
        self
    }

    /// Per-command resource caps applied to tool execution.
    pub fn with_tool_limits(
        mut self,
        command_timeout: Duration,
        max_output_bytes: usize,
        max_file_bytes: usize,
    ) -> Self {
        self.command_timeout = command_timeout;
        self.max_output_bytes = max_output_bytes;
        self.max_file_bytes = max_file_bytes;
        self
    }

    pub fn with_approval(mut self, approval: ApprovalPolicy) -> Self {
        self.approval = approval;
        self
    }

    pub fn with_sandbox_runner(
        mut self,
        executable: impl Into<PathBuf>,
        args: Vec<String>,
    ) -> Result<Self> {
        self.sandbox_runner =
            Some(ExternalRunnerConfig::new(executable, args).map_err(RuntimeError::Policy)?);
        Ok(self)
    }
}

pub fn build_headless(options: HeadlessOptions) -> Result<RuntimeParts> {
    let mut providers = providers::LlmProviderRegistry::new();
    providers.register(
        options.provider_id.clone(),
        Arc::new(providers::openai_compatible(
            reqwest::Client::new(),
            &options.base_url,
            options.model,
            options.api_key,
            "openai-compatible",
        )),
    );
    let mut policy = ExecutionPolicy::new(
        options.command_timeout,
        options.max_output_bytes,
        vec![options.api_key_env],
    )
    .map_err(RuntimeError::Policy)?
    .with_max_file_bytes(options.max_file_bytes)
    .map_err(RuntimeError::Policy)?
    .with_approval(options.approval);
    if let Some(runner) = options.sandbox_runner {
        policy = policy.with_external_runner(runner);
    }
    let spec = AgentSpec {
        name: "build".to_string(),
        provider: options.provider_id,
        system_prompt: "You are an expert software engineer operating non-interactively. Complete the requested task in the workspace, verify your work, and use tools as needed.".to_string(),
        tools: crate::agent::ToolFilter::All,
        budget: options.budget,
        max_history_bytes: None,
    };
    let spec: Arc<dyn Agent> = Arc::new(sized_agent(spec, DEFAULT_CONTEXT_TOKENS, None));
    let (event_tx, event_rx) = mpsc::channel(1_024);
    let (input_tx, input_rx) = mpsc::channel(256);
    let runner = Arc::new(AgentRunner::new(
        options.history,
        providers,
        tools::build_registry(),
        ExecutionContext::with_policy(options.workspace, policy),
        event_tx,
        input_tx,
        spec,
    ));
    Ok(RuntimeParts {
        runner,
        event_rx,
        input_rx,
        context_tokens: DEFAULT_CONTEXT_TOKENS,
        reasoning_effort: None,
        auto_approve: options.approval == ApprovalPolicy::AutoApprove,
        compaction_mode: CompactionMode::Auto,
    })
}

pub async fn build(config: &EngineConfig, options: RuntimeOptions) -> Result<RuntimeParts> {
    let RuntimeOptions {
        history,
        workspace,
        catalog,
        active_agent,
        active_model,
        context_limit,
        auto_approve,
        offline,
        models,
        credentials,
        compaction_mode,
    } = options;

    let providers = if offline {
        providers::LlmProviderRegistry::new()
    } else {
        providers::build_registry(&config.providers, &models, &credentials).await?
    };
    let context_tokens = choose_context_tokens(
        context_limit,
        models
            .get(&active_model)
            .and_then(|model| model.max_context_size),
    );

    let mut policy = ExecutionPolicy::new(
        Duration::from_secs(config.tools.command_timeout_secs),
        config.tools.max_output_bytes,
        providers::credential_environment(&config.providers, &models),
    )
    .map_err(RuntimeError::Policy)?
    .with_max_file_bytes(config.tools.max_file_bytes)
    .map_err(RuntimeError::Policy)?
    .with_approval(if auto_approve {
        ApprovalPolicy::AutoApprove
    } else {
        config.tools.approval
    });
    if let Some(runner) = &config.tools.sandbox_runner {
        policy = policy.with_external_runner(
            ExternalRunnerConfig::new(&runner.executable, runner.args.clone())
                .map_err(RuntimeError::Policy)?,
        );
    }
    let auto_approve = policy.approval() == ApprovalPolicy::AutoApprove;
    let spec: Arc<dyn Agent> = Arc::new(sized_agent(
        catalog.resolve(&active_agent, &active_model)?,
        context_tokens,
        models
            .get(&active_model)
            .and_then(|model| model.max_output_size),
    ));
    let resolver = spec_resolver(
        Arc::clone(&catalog),
        models.clone(),
        context_limit,
        context_tokens,
    );
    let (event_tx, event_rx) = mpsc::channel(1_024);
    let (input_tx, input_rx) = mpsc::channel(256);
    let runner = Arc::new(
        AgentRunner::new(
            history,
            providers,
            tools::build_registry(),
            ExecutionContext::with_policy(workspace, policy),
            event_tx,
            input_tx,
            spec,
        )
        .with_spec_resolver(resolver),
    );
    runner.set_compaction_mode(compaction_mode);
    let reasoning_effort = default_reasoning_effort(config, &models, &active_model);
    runner.set_reasoning_effort(reasoning_effort);

    Ok(RuntimeParts {
        runner,
        event_rx,
        input_rx,
        context_tokens,
        reasoning_effort,
        auto_approve,
        compaction_mode,
    })
}

struct RuntimeAgent {
    spec: AgentSpec,
    automatic: ResolvedHistoryBudget,
    context_tokens: u32,
}

impl Agent for RuntimeAgent {
    fn name(&self) -> &str {
        self.spec.name()
    }
    fn provider_id(&self) -> &str {
        self.spec.provider_id()
    }
    fn system_prompt(&self) -> &str {
        self.spec.system_prompt()
    }
    fn allowed_tools(&self) -> ToolFilter {
        self.spec.allowed_tools()
    }
    fn prompt_turn_budget(&self) -> PromptTurnBudget {
        self.spec.prompt_turn_budget()
    }
    fn max_history_bytes(&self) -> usize {
        self.spec.max_history_bytes()
    }
    fn resolved_history_budget(&self) -> ResolvedHistoryBudget {
        match self.spec.resolved_history_budget() {
            ResolvedHistoryBudget::Explicit(bytes) => ResolvedHistoryBudget::Explicit(bytes),
            ResolvedHistoryBudget::Automatic { .. } => self.automatic,
        }
    }
    fn context_window_tokens(&self) -> Option<u32> {
        Some(self.context_tokens)
    }
}

fn sized_agent(
    spec: AgentSpec,
    context_tokens: u32,
    max_output_tokens: Option<u32>,
) -> RuntimeAgent {
    RuntimeAgent {
        spec,
        automatic: ResolvedHistoryBudget::Automatic {
            context_tokens,
            max_output_tokens,
        },
        context_tokens,
    }
}

fn spec_resolver(
    catalog: Arc<AgentCatalog>,
    models: BTreeMap<String, ModelDescriptor>,
    configured_tokens: Option<u32>,
    fallback_tokens: u32,
) -> SpecResolver {
    Arc::new(move |selection: &AgentSelection| {
        let spec = catalog.resolve(&selection.agent, &selection.model)?;
        let window = configured_tokens
            .or_else(|| {
                models
                    .get(&selection.model)
                    .and_then(|model| model.max_context_size)
            })
            .unwrap_or(fallback_tokens);
        let output = models
            .get(&selection.model)
            .and_then(|model| model.max_output_size);
        Ok(Arc::new(sized_agent(spec, window, output)))
    })
}

/// The context window to size the history budget against.
///
/// The `[ui] context_limit` a person set wins over what the catalog says,
/// because it is the only one of the two that expresses an intent.
///
/// There is no live lookup here any more. This used to `GET {base}/models`
/// under a three-second timeout on **every launch**, uncached, purely to learn
/// a number the endpoint publishes and never changes within a release — three
/// seconds of startup latency, and a hard dependency on the network for a
/// context meter. `models.toml` holds that number now, and unlike the probe it
/// also covers a mid-session switch: the probe only ever ran for the model
/// that happened to be active at launch.
fn choose_context_tokens(configured: Option<u32>, catalog: Option<u32>) -> u32 {
    configured
        .or(catalog)
        .filter(|limit| *limit > 0)
        .unwrap_or(DEFAULT_CONTEXT_TOKENS)
}

fn default_reasoning_effort(
    config: &EngineConfig,
    models: &BTreeMap<String, ModelDescriptor>,
    active_model: &str,
) -> Option<ReasoningEffort> {
    let model = models.get(active_model)?;
    let thinking = model.capabilities.iter().any(|capability| {
        matches!(
            capability,
            ModelCapability::Thinking | ModelCapability::AlwaysThinking
        )
    }) || !model.support_efforts.is_empty();
    if !thinking {
        return None;
    }
    let supported = if model.support_efforts.is_empty() {
        ReasoningEffort::ALL.as_slice()
    } else {
        model.support_efforts.as_slice()
    };
    config
        .default_reasoning_effort
        .filter(|effort| supported.contains(effort))
        .or_else(|| {
            supported
                .contains(&ReasoningEffort::High)
                .then_some(ReasoningEffort::High)
        })
        .or_else(|| supported.first().copied())
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_CONTEXT_TOKENS, choose_context_tokens};

    #[test]
    fn an_explicit_context_limit_outranks_the_catalog() {
        assert_eq!(choose_context_tokens(Some(65_536), Some(128_000)), 65_536);
        assert_eq!(choose_context_tokens(None, Some(128_000)), 128_000);
    }

    /// A zero is a config mistake, not a window. Honouring it would give the
    /// history budget nothing to work with.
    #[test]
    fn an_unusable_limit_falls_back_to_the_default() {
        assert_eq!(choose_context_tokens(Some(0), None), DEFAULT_CONTEXT_TOKENS);
        assert_eq!(choose_context_tokens(None, None), DEFAULT_CONTEXT_TOKENS);
    }
}
