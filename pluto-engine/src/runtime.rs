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
use std::fmt;

use crate::credentials::{Credentials, SecretString};
use crate::history::History;
use crate::providers::{self, ProviderError, ProviderFailure};
use crate::tools::{self, ApprovalPolicy, ExecutionContext, ExecutionPolicy, ExternalRunnerConfig};

const DEFAULT_CONTEXT_TOKENS: u32 = 200_000;

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("unable to build providers: {0}")]
    Provider(#[from] ProviderError),
    #[error("invalid runtime policy: {0}")]
    Policy(#[source] anyhow::Error),
    #[error("unusable workspace: {0}")]
    Workspace(#[source] anyhow::Error),
    #[error("unable to resolve agent catalog entry: {0}")]
    Catalog(#[from] AgentCatalogError),
    #[error("unable to resolve agent: {0}")]
    Agent(#[from] AgentError),
    #[error("unable to build tools: {0}")]
    Tool(#[from] tools::ToolConfigError),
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
            compaction_mode: CompactionMode::default(),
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

/// How far a built runtime is from being able to answer a prompt.
///
/// One value rather than the pair of booleans this replaced: "nothing is
/// registered" and "the active selection resolves" are not independent, and
/// the pair could encode a state that cannot exist (no providers, yet an
/// active one resolving). The host maps this onto what it shows; the engine
/// only reports what it found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderReadiness {
    /// The active selection resolves to a registered provider.
    Ready,
    /// Providers are registered and the active selection names none of them.
    /// The state `/provider add` leaves behind: it writes the section and no
    /// `default_model`, so the next launch has models and no chosen one.
    /// Starting the actor loop here reproduces `unknown provider`, because
    /// `run_loop` validates the active provider before receiving anything.
    NoActiveModel,
    /// Nothing is registered: nothing was declared, or nothing declared could
    /// be built. `provider_failures` distinguishes those two.
    NoProviders,
}

impl ProviderReadiness {
    fn resolve(
        offline: bool,
        providers: &providers::LlmProviderRegistry,
        active_provider: &str,
    ) -> Self {
        // `offline` is the mock driver: it replaces the actor loop and answers
        // prompts without a registry, so an empty registry there means
        // "mocked", not "unusable" — reporting it as unusable sent every mock
        // session into the model picker.
        if offline || providers.get(active_provider).is_some() {
            return Self::Ready;
        }
        match providers.is_empty() {
            true => Self::NoProviders,
            false => Self::NoActiveModel,
        }
    }

    /// Whether a prompt can be answered as configured.
    pub fn is_ready(self) -> bool {
        matches!(self, Self::Ready)
    }
}

/// Fully wired runtime parts. The host owns task spawning and shutdown policy.
#[derive(Debug)]
pub struct RuntimeParts {
    pub runner: Arc<AgentRunner>,
    pub event_rx: mpsc::Receiver<AgentEvent>,
    pub input_rx: mpsc::Receiver<AgentInput>,
    pub context_tokens: u32,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub auto_approve: bool,
    pub compaction_mode: CompactionMode,
    /// Providers the config declared that are not in the registry, and why.
    /// Empty when everything declared was built — including when nothing was
    /// declared at all, which is the first-run state and not a failure.
    pub provider_failures: Vec<ProviderFailure>,
    /// How far this runtime is from being able to answer a prompt.
    pub readiness: ProviderReadiness,
}

/// Non-interactive runtime inputs that are not sourced from the model catalog.
#[derive(Debug)]
pub struct HeadlessOptions {
    history: Arc<History>,
    workspace: PathBuf,
    provider_id: String,
    model: String,
    base_url: String,
    api_key: SecretString,
    api_key_env: String,
    budget: PromptTurnBudget,
    command_timeout: Duration,
    max_output_bytes: usize,
    max_file_bytes: usize,
    approval: ApprovalPolicy,
    sandbox_runner: Option<ExternalRunnerConfig>,
    sandbox_mode: crate::config::SandboxMode,
    web_search: Option<(crate::config::WebSearchConfig, Credentials)>,
    model_context: ModelContext,
    extra_body: Option<providers::openai::ExtraBody>,
    retry: crate::config::RetryConfig,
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
            api_key: SecretString::from(api_key),
            api_key_env: api_key_env.into(),
            budget: PromptTurnBudget::default(),
            command_timeout: Duration::from_secs(30),
            max_output_bytes: 4 * 1024,
            max_file_bytes: 1024 * 1024,
            approval: ApprovalPolicy::Ask,
            sandbox_runner: None,
            sandbox_mode: crate::config::SandboxMode::Auto,
            web_search: None,
            model_context: ModelContext::default(),
            extra_body: None,
            retry: crate::config::RetryConfig::default(),
        }
    }

    /// How a failed model request is retried; defaults to two retries.
    pub fn with_retry_policy(mut self, retry: crate::config::RetryConfig) -> Self {
        self.retry = retry;
        self
    }

    /// Fields to merge into every request, from the endpoint's validated
    /// `extra_body`. Without it a catalog-selected headless run would send a
    /// different request body than the interactive runtime does for the same
    /// model.
    pub fn with_extra_body(mut self, extra_body: Option<providers::openai::ExtraBody>) -> Self {
        self.extra_body = extra_body;
        self
    }

    /// Size the history budget against the selected model rather than against
    /// the default window.
    ///
    /// Without this a headless run assumes [`DEFAULT_CONTEXT_TOKENS`] and
    /// discards the model's output reservation, so a small model is handed a
    /// history it cannot accept.
    pub fn with_model_context(mut self, model_context: ModelContext) -> Self {
        self.model_context = model_context;
        self
    }

    /// Per-prompt-turn resource limits.
    ///
    /// Deliberately separate from [`with_tool_limits`](Self::with_tool_limits):
    /// prompt turn policy ("how much work may this prompt cause") and per-command
    /// resource caps ("how long may one shell command run") are set by
    /// different people for different reasons, and one `with_limits` covering
    /// both invites passing one when you meant the other.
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

    /// Enable the configured web-search tool for headless runs.
    pub fn with_web_search(
        mut self,
        config: crate::config::WebSearchConfig,
        credentials: Credentials,
    ) -> Self {
        self.web_search = Some((config, credentials));
        self
    }

    /// Disable confinement entirely, restoring pre-sandbox behavior.
    pub fn without_sandbox(mut self) -> Self {
        self.sandbox_mode = crate::config::SandboxMode::Off;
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
    let provider = providers::openai_compatible(
        reqwest::Client::new(),
        &options.base_url,
        options.model,
        options.api_key,
        "openai-compatible",
    );
    let provider = match options.extra_body {
        Some(extra_body) => provider.with_extra_body(extra_body),
        None => provider,
    };
    providers.register(options.provider_id.clone(), Arc::new(provider));
    let web_search_envs = options
        .web_search
        .as_ref()
        .filter(|(config, _)| config.enabled)
        .map(|(config, _)| tools::web_search::credential_environments(config))
        .unwrap_or_default();
    let mut excluded_environment = vec![options.api_key_env.clone()];
    for environment in web_search_envs {
        if !excluded_environment.contains(&environment) {
            excluded_environment.push(environment);
        }
    }
    let tools = match options.web_search.as_ref() {
        Some((config, credentials)) => tools::build_registry_with_web_search(
            Some(config),
            credentials,
            tools::web_search::http_client().map_err(tools::ToolConfigError::WebSearch)?,
        )?,
        None => tools::build_registry(),
    };
    let mut policy = ExecutionPolicy::new(
        options.command_timeout,
        options.max_output_bytes,
        excluded_environment,
    )
    .map_err(RuntimeError::Policy)?
    .with_max_file_bytes(options.max_file_bytes)
    .map_err(RuntimeError::Policy)?
    .with_approval(options.approval);
    // Detection rather than a bare `if let`: a configured runner still wins,
    // but with none the platform sandbox is probed and used, so headless runs
    // get the same confinement interactive ones do.
    policy = policy.with_sandbox(tools::sandbox::detect(
        options.sandbox_mode,
        options.sandbox_runner,
        &options.workspace,
    ));
    let spec = AgentSpec {
        name: "build".to_string(),
        provider: options.provider_id,
        system_prompt: format!(
            "You are an expert software engineer operating non-interactively. Complete the requested task in the workspace, verify your work, and use tools as needed. {}",
            AgentSpec::TOOL_BATCHING_GUIDANCE
        ),
        tools: crate::agent::ToolFilter::All,
        budget: options.budget,
        max_history_bytes: None,
    };
    let (context_tokens, max_output_tokens) = options.model_context.resolve();
    let spec: Arc<dyn Agent> = Arc::new(sized_agent(spec, context_tokens, max_output_tokens));
    let (event_tx, event_rx) = mpsc::channel(1_024);
    let (input_tx, input_rx) = mpsc::channel(256);
    let runner = Arc::new(
        AgentRunner::new(
            options.history,
            providers,
            tools,
            ExecutionContext::with_policy(options.workspace, policy),
            event_tx,
            input_tx,
            spec,
        )
        .with_retry_policy(options.retry),
    );
    Ok(RuntimeParts {
        runner,
        event_rx,
        input_rx,
        context_tokens,
        reasoning_effort: None,
        auto_approve: options.approval == ApprovalPolicy::AutoApprove,
        compaction_mode: CompactionMode::default(),
        // `build_headless` constructs its one provider directly rather than
        // from `[providers.*]`, so there is nothing that could have failed.
        provider_failures: Vec::new(),
        readiness: ProviderReadiness::Ready,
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

    // A declared provider that cannot be built does not stop the runtime being
    // constructed: the failures travel to the host on `RuntimeParts`, which is
    // what lets the TUI start, say which provider is unusable, and offer the
    // form that fixes it. Aborting here printed one line to a terminal that had
    // not been set up yet.
    let (providers, provider_failures) = if offline {
        (providers::LlmProviderRegistry::new(), Vec::new())
    } else {
        let build = providers::build_registry(&config.providers, &models, &credentials).await;
        (build.registry, build.failures)
    };
    // `offline` is the mock driver, which answers prompts without a registry;
    // reporting it as provider-less would send the mock UI into onboarding.

    let (context_tokens, max_output_tokens) =
        ModelContext::for_model(context_limit, models.get(&active_model)).resolve();

    let excluded_environment = credential_environment(config, &models);
    let mut policy = ExecutionPolicy::new(
        Duration::from_secs(config.tools.command_timeout_secs),
        config.tools.max_output_bytes,
        excluded_environment,
    )
    .map_err(RuntimeError::Policy)?
    .with_max_file_bytes(config.tools.max_file_bytes)
    .map_err(RuntimeError::Policy)?
    .with_approval(if auto_approve {
        ApprovalPolicy::AutoApprove
    } else {
        config.tools.approval
    });
    let configured_runner = config
        .tools
        .sandbox_runner
        .as_ref()
        .map(|runner| ExternalRunnerConfig::new(&runner.executable, runner.args.clone()))
        .transpose()
        .map_err(RuntimeError::Policy)?;
    policy = policy.with_sandbox(tools::sandbox::detect(
        config.tools.sandbox,
        configured_runner,
        &workspace,
    ));
    let auto_approve = policy.approval() == ApprovalPolicy::AutoApprove;
    let spec: Arc<dyn Agent> = Arc::new(sized_agent(
        catalog.resolve(&active_agent, &active_model)?,
        context_tokens,
        max_output_tokens,
    ));
    let readiness = ProviderReadiness::resolve(offline, &providers, spec.provider_id());
    let resolver = spec_resolver(
        Arc::clone(&catalog),
        models.clone(),
        context_limit,
        context_tokens,
    );
    let (event_tx, event_rx) = mpsc::channel(1_024);
    let (input_tx, input_rx) = mpsc::channel(256);
    let tools = tools::build_registry_with_web_search(
        if offline {
            None
        } else {
            config.tools.web_search.as_ref()
        },
        &credentials,
        tools::web_search::http_client().map_err(tools::ToolConfigError::WebSearch)?,
    )?;
    let runner = Arc::new(
        AgentRunner::new(
            history,
            providers,
            tools,
            ExecutionContext::new(workspace, policy).map_err(RuntimeError::Workspace)?,
            event_tx,
            input_tx,
            spec,
        )
        .with_spec_resolver(resolver)
        // `[runtime.retry]` is read here as well as by headless runs: it is the
        // interactive session that hits provider faults, and a knob only
        // `pluto run` honored would be a trap.
        .with_retry_policy(
            config
                .runtime
                .as_ref()
                .map(|runtime| runtime.retry)
                .unwrap_or_default(),
        ),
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
        provider_failures,
        readiness,
    })
}

#[derive(Debug)]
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

/// Every environment variable this process may authenticate with: provider
/// credentials, including `api_key_env` overrides, and the web-search key.
///
/// One derivation, used by [`build`] and by [`reload_providers`], because two
/// independent ones are exactly how a provider configured mid-session became
/// live with its credential still visible to `bash`. Web-search names are
/// included regardless of the driver: hiding a variable the process is not
/// currently reading costs nothing, and the alternative is a second condition
/// that can disagree with the first.
pub fn credential_environment(
    config: &EngineConfig,
    models: &BTreeMap<String, ModelDescriptor>,
) -> Vec<String> {
    let mut names = providers::credential_environment(&config.providers, models);
    if let Some(web_search) = &config.tools.web_search
        && web_search.enabled
    {
        for environment in tools::web_search::credential_environments(web_search) {
            if !names.contains(&environment) {
                names.push(environment);
            }
        }
    }
    names
}

/// A rebuilt provider registry, the resolver that selects from it, and the
/// credential policy that must be published with it.
pub struct ProviderReload {
    pub registry: providers::LlmProviderRegistry,
    pub resolver: SpecResolver,
    pub failures: Vec<ProviderFailure>,
    /// Credential variables the reloaded providers read. Handed to
    /// [`AgentRunner::reload_providers`] with the registry, not derived
    /// separately by the host.
    pub credential_environment: Vec<String>,
}

/// Hand-written because [`SpecResolver`] is a boxed closure, which has no
/// `Debug` and cannot be given one. The resolver is reported as present or
/// absent, which is the part a reader of a debug line can act on.
impl fmt::Debug for ProviderReload {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderReload")
            .field("registry", &self.registry)
            .field("resolver", &"<closure>")
            .field("failures", &self.failures)
            .field("credential_environment", &self.credential_environment)
            .finish()
    }
}

/// Rebuild the provider half of the runtime from a re-read config.
///
/// The provider registry is otherwise built once at launch, which made a
/// provider configured mid-session unusable until the process was restarted —
/// on a fresh install, that meant the first thing a new user had to do was
/// quit. This is the same construction `build` performs, exposed on its own so
/// a host can hand the result to [`AgentRunner::reload_providers`] instead of
/// rebuilding the runner, its channels, and the tasks reading them.
///
/// The resolver is rebuilt with it, not reused: it closes over the model
/// catalog, and a reload exists precisely because that catalog changed.
pub async fn reload_providers(
    config: &EngineConfig,
    catalog: Arc<AgentCatalog>,
    models: BTreeMap<String, ModelDescriptor>,
    credentials: &Credentials,
    context_limit: Option<u32>,
    context_tokens: u32,
) -> ProviderReload {
    let build = providers::build_registry(&config.providers, &models, credentials).await;
    let credential_environment = credential_environment(config, &models);
    ProviderReload {
        registry: build.registry,
        resolver: spec_resolver(catalog, models, context_limit, context_tokens),
        failures: build.failures,
        credential_environment,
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

/// What a history budget is sized from, resolved identically for every
/// frontend.
///
/// Exists so the interactive and headless paths cannot drift: a frontend that
/// skips this and hardcodes [`DEFAULT_CONTEXT_TOKENS`] sends a 32k model the
/// history a 200k model can hold, and the overflow surfaces as a provider error
/// rather than as trimming.
#[derive(Debug, Clone, Copy, Default)]
pub struct ModelContext {
    /// The `[ui] context_limit` a person set, which outranks the catalog.
    configured_limit: Option<u32>,
    /// The window the catalog publishes for this model.
    max_context_size: Option<u32>,
    /// The model's output reservation, subtracted from the window before the
    /// history budget is computed.
    max_output_size: Option<u32>,
}

impl ModelContext {
    /// The one place a [`ModelDescriptor`] is read for sizing.
    pub fn for_model(configured_limit: Option<u32>, model: Option<&ModelDescriptor>) -> Self {
        Self {
            configured_limit,
            max_context_size: model.and_then(|model| model.max_context_size),
            max_output_size: model.and_then(|model| model.max_output_size),
        }
    }

    /// The window to size against, and the output reservation to hold back.
    fn resolve(self) -> (u32, Option<u32>) {
        (
            choose_context_tokens(self.configured_limit, self.max_context_size),
            self.max_output_size,
        )
    }
}

/// The context window to size the history budget against.
///
/// The `[ui] context_limit` a person set wins over what the catalog says,
/// because it is the only one of the two that expresses an intent.
///
/// Deliberately no live lookup. A `GET {base}/models` on every launch buys a
/// number the endpoint publishes and never changes within a release, and costs
/// startup latency plus a hard network dependency for a context meter. It is
/// also narrower than it looks: a launch-time probe only covers the model that
/// happened to be active then, while `models.toml` covers a mid-session switch
/// too.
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
    use super::{DEFAULT_CONTEXT_TOKENS, ProviderReadiness, choose_context_tokens, providers};
    use crate::credentials::SecretString;
    use crate::registry::Registry;
    use std::sync::Arc;

    fn registry_with(name: &str) -> providers::LlmProviderRegistry {
        let mut registry: providers::LlmProviderRegistry = Registry::new();
        registry.register(
            name,
            Arc::new(providers::openai_compatible(
                reqwest::Client::new(),
                "http://localhost:1234/v1",
                "model".to_string(),
                SecretString::from("key"),
                "test",
            )),
        );
        registry
    }

    /// The three states are decided from the registry alone, and they are not
    /// independent: "nothing registered" and "the active one resolves" cannot
    /// both hold, which is why this is one value and not two booleans.
    #[test]
    fn readiness_distinguishes_no_providers_from_no_selection() {
        assert_eq!(
            ProviderReadiness::resolve(false, &Registry::new(), "openrouter"),
            ProviderReadiness::NoProviders
        );
        assert_eq!(
            ProviderReadiness::resolve(false, &registry_with("openrouter"), ""),
            ProviderReadiness::NoActiveModel
        );
        assert_eq!(
            ProviderReadiness::resolve(false, &registry_with("openrouter"), "openrouter"),
            ProviderReadiness::Ready
        );
    }

    /// The mock driver replaces the actor loop and answers prompts without a
    /// registry, so an empty one is "mocked", not "unusable". Reporting it as
    /// unusable sent every `--mock` session into the model picker instead of
    /// its scripted session.
    #[test]
    fn an_offline_runtime_is_ready_with_an_empty_registry() {
        assert_eq!(
            ProviderReadiness::resolve(true, &Registry::new(), ""),
            ProviderReadiness::Ready
        );
        assert!(ProviderReadiness::Ready.is_ready());
        assert!(!ProviderReadiness::NoActiveModel.is_ready());
    }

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
