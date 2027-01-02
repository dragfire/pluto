//! Construction of a runnable agent from validated engine configuration.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use async_trait::async_trait;
use thiserror::Error;
use tokio::sync::mpsc;

use crate::access::{
    ApprovalPrompts, CapabilityReport, ExternalAccessInputs, PromptSourcePaths,
    RequestBudgetFailure, assemble_configured_read_roots,
};
use crate::agent::subagent::{SubagentRuntimeHandle, SubagentSupervisor};
use crate::agent::{
    Agent, AgentCatalog, AgentCatalogError, AgentError, AgentEvent, AgentInput, AgentRunner,
    AgentSelection, AgentSpec, ChildActivitySink, ChildRunRequest, ChildRunnerError,
    ChildRunnerFactory, OneRunActor, PromptTurnBudget, ResolvedChildAgent, SpecResolver,
};
use crate::agent::{ExactToolName, ResolvedHistoryBudget, ToolFilter, ToolPattern};
use crate::config::CompactionMode;
use crate::config::{
    AccessConfig, EngineConfig, InstructionsConfig, ModelCapability, ModelDescriptor,
    ReasoningEffort,
};
use crate::context::SessionPromptSnapshot;
use crate::credentials::{Credentials, SecretString};
use crate::history::History;
use crate::instructions::{
    self, InstructionFailure, InstructionFailureKind, InstructionRoots, LoadedInstructions,
};
use crate::mcp::{McpRuntime, McpRuntimeInput};
use crate::providers::{self, ProviderError, ProviderFailure};
use crate::skills::{self, LoadedSkills, SkillFailure, SkillFailureKind, SkillRoots};
use crate::tools::subagent::{DelegationCapability, DelegationSupport, SubagentChoice};
use crate::tools::{
    self, ApprovalPolicy, ExecutionContext, ExecutionPolicy, ExternalRunnerConfig, ToolRegistry,
    WriteCapability,
};

const DEFAULT_CONTEXT_TOKENS: u32 = 200_000;

const CHILD_REPORT_GUIDANCE: &str = concat!(
    "When reporting completion, use these three sections:\n\n",
    "## Summary\nState what you completed.\n\n",
    "## Verification\nList each check you actually ran and its result. ",
    "If you ran no checks, say `Not run` and give the reason. Never claim ",
    "a check passed unless you observed that result.\n\n",
    "## Unresolved\nList remaining work, or say `None`. You may use ",
    "`## Remaining work` instead of this heading."
);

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
    #[error("unable to construct child runtime: {0}")]
    ChildRunner(#[source] ChildRuntimeBuildError),
    #[error("unable to initialize the subagent runtime identity: {0}")]
    RuntimeKey(#[from] crate::identity::RuntimeKeyGenerationError),
}

/// Provider-neutral construction failures retained by delegation tools.
#[derive(Debug, Error)]
pub enum ChildRuntimeBuildError {
    #[error("agent catalog could not resolve the child: {0}")]
    Catalog(#[source] AgentCatalogError),
    #[error("child runner could not be constructed: {0}")]
    Agent(#[source] AgentError),
    #[error("child operation identity could not be allocated: {0}")]
    OperationIdentity(#[source] crate::identity::OperationIdGenerationError),
    #[error("root operation {operation} is no longer active")]
    OperationFinished {
        operation: crate::identity::OperationId,
    },
    #[error("child history could not be initialized: {0}")]
    History(#[source] crate::history::HistoryError),
    #[error("the root runner is no longer available")]
    RootRunnerUnavailable,
    #[error("the root runtime has not bound a session")]
    RootSessionUnbound,
    #[error("child runtime failure: {0}")]
    RuntimeFailure(String),
}

impl From<ChildRunnerError> for ChildRuntimeBuildError {
    fn from(error: ChildRunnerError) -> Self {
        match error {
            ChildRunnerError::UnknownAgent { name, available } => Self::RuntimeFailure(format!(
                "unknown agent {name}; available agents: {available:?}"
            )),
            ChildRunnerError::Catalog(error) => Self::Catalog(error),
            ChildRunnerError::Agent(error) => Self::Agent(error),
            ChildRunnerError::OperationId(error) => Self::OperationIdentity(error),
            ChildRunnerError::OperationFinished { operation } => {
                Self::OperationFinished { operation }
            }
            ChildRunnerError::RootRunnerUnavailable => Self::RootRunnerUnavailable,
            ChildRunnerError::RootSessionUnbound => Self::RootSessionUnbound,
            ChildRunnerError::RuntimeFailure(message) => Self::RuntimeFailure(message),
            ChildRunnerError::History(error) => Self::History(error),
        }
    }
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
    /// The merged catalog this runtime selects from — synced entries overlaid
    /// with the configured ones. Supplied by the host rather than derived
    /// here, because reading the cache means knowing where it lives, and the
    /// engine does not own paths.
    models: BTreeMap<String, ModelDescriptor>,
    /// Provider API keys from `~/.pluto/credentials.toml`. Supplied by the
    /// host for the same reason as `models`: the engine does not own paths.
    credentials: Credentials,
    compaction_mode: CompactionMode,
    delegation_capability: DelegationCapability,
    paths: HostPathPolicy,
    mcp: McpRuntimeInput,
}

/// Path inputs only the host knows, and whether anyone can approve more of
/// them. The engine never discovers a home directory itself.
#[derive(Debug, Default)]
struct HostPathPolicy {
    protected_roots: Vec<PathBuf>,
    extra_read_roots: Vec<PathBuf>,
    prompt_sources: PromptSourcePaths,
    prompts: ApprovalPrompts,
    offline: bool,
}

/// Fix the path policy before any runner or child can see the context.
fn apply_path_policy(
    context: ExecutionContext,
    access: &AccessConfig,
    paths: HostPathPolicy,
) -> (ExecutionContext, CapabilityReport, InstructionRoots) {
    let (mode, read_scope) = ExternalAccessInputs {
        prompts: paths.prompts,
        enabled: access.enabled_external_approvals,
        offline: paths.offline,
    }
    .select();
    let context = context
        .with_external_access(mode)
        .with_read_scope_display(read_scope);
    let roots = assemble_configured_read_roots(
        context.workspace_root(),
        &access.extra_read_roots,
        &paths.extra_read_roots,
        &access.dependency_caches,
        &paths.protected_roots,
        &paths.prompt_sources,
    );
    let context = context
        .with_protected_roots(paths.protected_roots)
        .with_read_roots(roots.paths());
    let context = match &paths.prompt_sources.home_dir {
        Some(home) => context.with_home_dir(home),
        None => context,
    };
    let mut discovery = roots.discovery_paths().into_iter();
    let instruction_roots = InstructionRoots {
        // Assembly lists the canonical workspace first.
        workspace: discovery
            .next()
            .unwrap_or_else(|| context.workspace_root().to_path_buf()),
        extra_roots: discovery.collect(),
        caches: roots
            .entries
            .iter()
            .filter(|entry| !entry.source.is_discovery_source())
            .map(|entry| entry.path.clone())
            .collect(),
        protected: context.protected_roots().to_vec(),
        sources: paths.prompt_sources,
    };
    let report = CapabilityReport {
        path_failures: roots.failures,
        ..CapabilityReport::default()
    };
    (context, report, instruction_roots)
}

/// Skills are looked for under the same roots as instructions.
fn skill_roots(roots: &InstructionRoots) -> SkillRoots {
    SkillRoots {
        workspace: roots.workspace.clone(),
        extra_roots: roots.extra_roots.clone(),
        protected: roots.protected.clone(),
        sources: roots.sources.clone(),
    }
}

fn prompt_snapshot(
    loaded: LoadedInstructions,
    skills: LoadedSkills,
    report: &mut CapabilityReport,
) -> Arc<SessionPromptSnapshot> {
    report.instructions = loaded.failures;
    report.skills = skills.failures;
    Arc::new(SessionPromptSnapshot {
        instructions_block: loaded.block,
        nested_instructions: loaded.nested,
        skills: Arc::new(skills.catalog),
    })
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
            models: BTreeMap::new(),
            credentials: Credentials::default(),
            compaction_mode: CompactionMode::default(),
            delegation_capability: DelegationCapability {
                approvals: DelegationSupport::Unavailable,
            },
            paths: HostPathPolicy::default(),
            mcp: McpRuntimeInput::default(),
        }
    }

    /// The MCP servers to start with the runtime. Without it there are none.
    pub fn with_mcp(mut self, mcp: McpRuntimeInput) -> Self {
        self.mcp = mcp;
        self
    }

    /// Whether [`build`] will start a process of an MCP server. It can then
    /// take as long as the longest startup timeout.
    pub fn starts_mcp_servers(&self) -> bool {
        !self.paths.offline && self.mcp.starts_servers()
    }

    /// Roots no filesystem tool may read or write, whatever else allows it.
    pub fn with_protected_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.paths.protected_roots = roots;
        self
    }

    /// Read-only roots beside the workspace, merged with `[access]`.
    pub fn with_extra_read_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.paths.extra_read_roots = roots;
        self
    }

    pub fn with_prompt_sources(mut self, sources: PromptSourcePaths) -> Self {
        self.paths.prompt_sources = sources;
        self
    }

    /// Declare that a user answers this runtime's approval requests. Without
    /// it, files outside the configured roots are refused and never asked for.
    pub fn with_approval_prompts(mut self, prompts: ApprovalPrompts) -> Self {
        self.paths.prompts = prompts;
        self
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

    /// Enable the delegation modes supported by the host that will consume
    /// this runtime's scoped subagent events and controls.
    pub fn with_delegation_capability(mut self, capability: DelegationCapability) -> Self {
        self.delegation_capability = capability;
        self
    }

    /// Builds runner wiring without live providers for deterministic fixture playback.
    pub fn without_providers(mut self) -> Self {
        self.paths.offline = true;
        self
    }
}

/// How far a built runtime is from being able to answer a prompt.
///
/// One value rather than two booleans: "nothing is registered" and "the active
/// selection resolves" are not independent, and a pair could encode a state
/// that cannot exist. The host maps this onto what it shows; the engine only
/// reports what it found.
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
        // "mocked", not "unusable" — reporting it as unusable would send every
        // mock session into the model picker.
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
    /// Scoped child control and restore surface, when the host enabled it.
    pub subagents: Option<SubagentRuntimeHandle>,
    /// The capability advertised to model-facing delegation tools.
    pub delegation_capability: DelegationCapability,
    /// What was asked for and could not be provided. Hosts show it; nothing in
    /// it stops the runtime from working.
    pub capability_report: CapabilityReport,
    /// The MCP servers of this runtime. The host MUST keep the manager and shut
    /// it down once the runner and the children have stopped.
    pub mcp: McpRuntime,
}

#[derive(Debug)]
struct RuntimeChildFactory {
    history: Arc<History>,
    catalog: Arc<AgentCatalog>,
    root: Mutex<Weak<AgentRunner>>,
}

impl RuntimeChildFactory {
    fn new(history: Arc<History>, catalog: Arc<AgentCatalog>) -> Self {
        Self {
            history,
            catalog,
            root: Mutex::new(Weak::new()),
        }
    }

    fn attach_root(&self, root: &Arc<AgentRunner>) {
        *self
            .root
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::downgrade(root);
    }

    fn root(&self) -> std::result::Result<Arc<AgentRunner>, ChildRunnerError> {
        self.root
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .upgrade()
            .ok_or(ChildRunnerError::RootRunnerUnavailable)
    }
}

#[async_trait]
impl ChildRunnerFactory for RuntimeChildFactory {
    fn choices(&self) -> Vec<SubagentChoice> {
        self.catalog
            .entries()
            .map(|entry| SubagentChoice {
                name: entry.name().to_string(),
                description: entry.description().map(str::to_string),
            })
            .collect()
    }

    fn resolve(&self, name: &str) -> std::result::Result<ResolvedChildAgent, ChildRunnerError> {
        if self.catalog.get(name).is_none() {
            return Err(ChildRunnerError::UnknownAgent {
                name: name.to_string(),
                available: self
                    .catalog
                    .entries()
                    .map(|entry| entry.name().to_string())
                    .collect(),
            });
        }
        let root = self.root()?;
        let selection = AgentSelection::new(name, root.selection().model);
        let runtime = root
            .child_runtime_snapshot(&selection)
            .map_err(ChildRunnerError::Agent)?;
        let write_capability = child_tools(runtime.spec.clone(), &runtime.tools).2;
        Ok(ResolvedChildAgent::new(runtime, write_capability))
    }

    async fn start_one_run(
        &self,
        request: ChildRunRequest,
        _host: Arc<dyn crate::tools::subagent::SubagentHost>,
        activity: ChildActivitySink,
    ) -> std::result::Result<OneRunActor, ChildRunnerError> {
        let ChildRunRequest {
            session_id,
            id,
            owner_operation,
            actor_operation,
            prompt,
            token_ceiling,
            agent,
            ..
        } = request;
        let token_ceiling = match owner_operation {
            Some(owner) if owner != actor_operation => token_ceiling,
            _ => {
                return Err(ChildRunnerError::RuntimeFailure(
                    "owned child is missing a distinct operation owner".to_string(),
                ));
            }
        };
        let root = self.root()?;
        let runtime = agent.into_runtime();
        let (tools, child_spec, _) = child_tools(runtime.spec, &runtime.tools);
        let (event_tx, event_rx) = mpsc::channel(1_024);
        let (input_tx, input_rx) = mpsc::channel(256);
        let proposal = Arc::new(Mutex::new(None));
        let mut runner = AgentRunner::new(
            Arc::clone(&self.history),
            runtime.providers,
            tools,
            root.execution_context().child(id.clone()),
            event_tx,
            input_tx,
            child_spec,
        )
        .with_shared_approval_grants(runtime.grants)
        .with_prompt_snapshot(Arc::clone(root.prompt_snapshot()))
        .with_retry_policy(runtime.retry);
        runner.set_reasoning_effort(runtime.reasoning_effort);
        runner.set_compaction_mode(runtime.compaction_mode);
        runner
            .configure_one_run(
                actor_operation,
                prompt,
                activity,
                token_ceiling,
                Arc::clone(&proposal),
            )
            .map_err(ChildRunnerError::Agent)?;
        Ok(OneRunActor::start(
            id,
            actor_operation,
            Arc::new(runner),
            event_rx,
            input_rx,
            proposal,
            session_id,
        ))
    }
}

struct FilteredChildAgent {
    inner: Arc<dyn Agent>,
    tools: ToolFilter,
    system_prompt: String,
}

impl fmt::Debug for FilteredChildAgent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FilteredChildAgent")
            .field("agent_name", &self.inner.name())
            .field("tools", &self.tools)
            .field("system_prompt_bytes", &self.system_prompt.len())
            .finish()
    }
}

impl Agent for FilteredChildAgent {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn provider_id(&self) -> &str {
        self.inner.provider_id()
    }

    fn system_prompt(&self) -> &str {
        &self.system_prompt
    }

    fn allowed_tools(&self) -> ToolFilter {
        self.tools.clone()
    }

    fn prompt_turn_budget(&self) -> PromptTurnBudget {
        self.inner.prompt_turn_budget()
    }

    fn max_history_bytes(&self) -> usize {
        self.inner.max_history_bytes()
    }

    fn resolved_history_budget(&self) -> ResolvedHistoryBudget {
        self.inner.resolved_history_budget()
    }

    fn automatic_budget_inputs(&self) -> (u32, Option<u32>) {
        self.inner.automatic_budget_inputs()
    }
}

fn child_tools(
    spec: Arc<dyn Agent>,
    available: &ToolRegistry,
) -> (ToolRegistry, Arc<dyn Agent>, WriteCapability) {
    let authored_filter = spec.allowed_tools();
    let mut registry = ToolRegistry::new();
    let mut capability = WriteCapability::ReadOnly;
    let mut exposed = Vec::new();
    for (name, tool) in available.items() {
        if crate::tools::subagent::is_subagent_tool(name)
            || !authored_filter.admits_registered(available, tool.as_ref())
        {
            continue;
        }
        let pattern = match name.parse::<ExactToolName>() {
            Ok(name) => ToolPattern::Exact(name),
            Err(error) => {
                tracing::warn!(tool = name, %error, "leaving a tool out of a child agent");
                continue;
            }
        };
        match tool.write_capability() {
            WriteCapability::Untracked => capability = WriteCapability::Untracked,
            WriteCapability::Tracked if capability == WriteCapability::ReadOnly => {
                capability = WriteCapability::Tracked;
            }
            WriteCapability::Tracked | WriteCapability::ReadOnly => {}
        }
        registry.register(name, Arc::clone(tool));
        exposed.push(pattern);
    }
    let child_spec: Arc<dyn Agent> = Arc::new(FilteredChildAgent {
        system_prompt: format!("{}\n\n{CHILD_REPORT_GUIDANCE}", spec.system_prompt()),
        inner: spec,
        tools: ToolFilter::Subset(exposed),
    });
    (registry, child_spec, capability)
}

/// Non-interactive runtime inputs that are not sourced from the model catalog.
///
/// It cannot declare [`ApprovalPrompts`], because nobody can answer one here.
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
    catalog: Option<Arc<AgentCatalog>>,
    access: AccessConfig,
    instructions: InstructionsConfig,
    paths: HostPathPolicy,
    mcp: McpRuntimeInput,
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
            catalog: None,
            access: AccessConfig::default(),
            instructions: InstructionsConfig::default(),
            paths: HostPathPolicy::default(),
            mcp: McpRuntimeInput::default(),
        }
    }

    /// The MCP servers to start with the runtime. Without it there are none.
    pub fn with_mcp(mut self, mcp: McpRuntimeInput) -> Self {
        self.mcp = mcp;
        self
    }

    /// Whether [`build_headless`] will start a process of an MCP server. It can
    /// then take as long as the longest startup timeout.
    pub fn starts_mcp_servers(&self) -> bool {
        self.mcp.starts_servers()
    }

    /// The `[access]` section of the configuration.
    pub fn with_access(mut self, access: AccessConfig) -> Self {
        self.access = access;
        self
    }

    /// The `[instructions]` section of the configuration.
    pub fn with_instructions(mut self, instructions: InstructionsConfig) -> Self {
        self.instructions = instructions;
        self
    }

    /// Roots no filesystem tool may read or write, whatever else allows it.
    pub fn with_protected_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.paths.protected_roots = roots;
        self
    }

    /// Read-only roots beside the workspace, merged with `[access]`.
    pub fn with_extra_read_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.paths.extra_read_roots = roots;
        self
    }

    pub fn with_prompt_sources(mut self, sources: PromptSourcePaths) -> Self {
        self.paths.prompt_sources = sources;
        self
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

    /// Supply the host's validated agent catalog for non-interactive runs.
    /// Without one, the real built-in catalog is used.
    pub fn with_agent_catalog(mut self, catalog: Arc<AgentCatalog>) -> Self {
        self.catalog = Some(catalog);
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

fn install_background_observer(
    execution_context: &ExecutionContext,
    event_tx: mpsc::Sender<AgentEvent>,
) {
    execution_context
        .background_commands()
        .set_event_observer(move |event| {
            if let Err(error) = event_tx.try_send(event) {
                match error {
                    mpsc::error::TrySendError::Full(_) => tracing::warn!(
                        "background command progress event dropped because event channel is full"
                    ),
                    mpsc::error::TrySendError::Closed(_) => {
                        tracing::debug!("background command progress event channel closed")
                    }
                }
            }
        });
}

/// Dropping the future leaves no MCP server behind.
pub async fn build_headless(options: HeadlessOptions) -> Result<RuntimeParts> {
    let catalog = options
        .catalog
        .clone()
        .unwrap_or_else(|| Arc::new(AgentCatalog::builder().with_builtins().build()));
    let delegation_capability = DelegationCapability::operation_only();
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
    for environment in web_search_envs
        .into_iter()
        .chain(options.mcp.hidden_variables())
    {
        if !excluded_environment.contains(&environment) {
            excluded_environment.push(environment);
        }
    }
    let mut tools = match options.web_search.as_ref() {
        Some((config, credentials)) => tools::build_registry_with_web_search(
            Some(config),
            credentials,
            tools::web_search::http_client().map_err(tools::ToolConfigError::WebSearch)?,
        )?,
        None => tools::build_registry(),
    };
    tools::recall_result::register(&mut tools, Arc::clone(&options.history));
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
    let factory = Arc::new(RuntimeChildFactory::new(
        Arc::clone(&options.history),
        Arc::clone(&catalog),
    ));
    let supervisor = SubagentSupervisor::new(Arc::clone(&options.history), factory.clone())?;
    tools::subagent::register_tools(&mut tools, supervisor.host(), delegation_capability);
    let (event_tx, event_rx) = mpsc::channel(1_024);
    let (input_tx, input_rx) = mpsc::channel(256);
    let resolver = spec_resolver(
        Arc::clone(&catalog),
        BTreeMap::new(),
        Some(context_tokens),
        context_tokens,
    );
    let (execution_context, mut capability_report, instruction_roots) = apply_path_policy(
        ExecutionContext::with_policy(options.workspace, policy),
        &options.access,
        options.paths,
    );
    let prompt_snapshot = prompt_snapshot(
        instructions::load(&instruction_roots, &options.instructions),
        skills::load(&skill_roots(&instruction_roots)),
        &mut capability_report,
    );
    tools::skills::register(&mut tools, &prompt_snapshot.skills);
    install_background_observer(&execution_context, event_tx.clone());
    let mut mcp = McpRuntime::start(options.mcp, execution_context.workspace_root()).await;
    let runner = Arc::new(
        AgentRunner::new(
            Arc::clone(&options.history),
            providers,
            tools,
            execution_context,
            event_tx,
            input_tx,
            spec,
        )
        .with_retry_policy(options.retry)
        .with_prompt_snapshot(prompt_snapshot)
        .with_mcp_tools(&mut mcp)
        .with_spec_resolver(resolver),
    );
    capability_report.mcp = mcp.status();
    let ready = (|| {
        factory.attach_root(&runner);
        runner.install_subagent_runtime(Arc::new(supervisor.clone()))?;
        match runner.active_request_overflow()? {
            Some(reason) => Err(AgentError::Configuration(reason)),
            None => Ok(()),
        }
    })();
    if let Err(error) = ready {
        mcp.manager.shutdown().await;
        return Err(RuntimeError::Agent(error));
    }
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
        subagents: Some(supervisor.runtime_handle()),
        delegation_capability,
        capability_report,
        mcp,
    })
}

/// Dropping the future leaves no MCP server behind.
pub async fn build(config: &EngineConfig, options: RuntimeOptions) -> Result<RuntimeParts> {
    let RuntimeOptions {
        history,
        workspace,
        catalog,
        active_agent,
        active_model,
        context_limit,
        auto_approve,
        models,
        credentials,
        compaction_mode,
        delegation_capability,
        paths,
        mcp,
    } = options;
    let offline = paths.offline;

    // A declared provider that cannot be built does not stop the runtime being
    // constructed: the failures travel to the host on `RuntimeParts`, which is
    // what lets the TUI start, say which provider is unusable, and offer the
    // form that fixes it. An abort here would print to a terminal that is not
    // set up yet.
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

    let mut excluded_environment = credential_environment(config, &models);
    excluded_environment.extend(mcp.hidden_variables());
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
    let mut tools = tools::build_registry_with_web_search(
        if offline {
            None
        } else {
            config.tools.web_search.as_ref()
        },
        &credentials,
        tools::web_search::http_client().map_err(tools::ToolConfigError::WebSearch)?,
    )?;
    tools::recall_result::register(&mut tools, Arc::clone(&history));
    let factory = Arc::new(RuntimeChildFactory::new(
        Arc::clone(&history),
        Arc::clone(&catalog),
    ));
    let supervisor = SubagentSupervisor::new(Arc::clone(&history), factory.clone())?;
    tools::subagent::register_tools(&mut tools, supervisor.host(), delegation_capability);
    let (execution_context, mut capability_report, instruction_roots) = apply_path_policy(
        ExecutionContext::new(workspace, policy).map_err(RuntimeError::Workspace)?,
        &config.access,
        paths,
    );
    let limits = config.instructions.clone();
    let workspace = instruction_roots.workspace.clone();
    let skill_roots = skill_roots(&instruction_roots);
    let loaded =
        tokio::task::spawn_blocking(move || instructions::load(&instruction_roots, &limits))
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "starting without repository instructions");
                LoadedInstructions {
                    nested: Default::default(),
                    block: None,
                    failures: vec![InstructionFailure {
                        path: workspace.clone(),
                        kind: InstructionFailureKind::LoaderFailed,
                    }],
                }
            });
    let loaded_skills = tokio::task::spawn_blocking(move || skills::load(&skill_roots))
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "starting without skills");
            LoadedSkills {
                catalog: Default::default(),
                failures: vec![SkillFailure {
                    path: workspace,
                    kind: SkillFailureKind::LoaderFailed,
                }],
            }
        });
    let prompt_snapshot = prompt_snapshot(loaded, loaded_skills, &mut capability_report);
    tools::skills::register(&mut tools, &prompt_snapshot.skills);
    install_background_observer(&execution_context, event_tx.clone());
    let mcp = mcp.with_enabled(!offline);
    let mut mcp = McpRuntime::start(mcp, execution_context.workspace_root()).await;
    let runner = Arc::new(
        AgentRunner::new(
            Arc::clone(&history),
            providers,
            tools,
            execution_context,
            event_tx,
            input_tx,
            spec,
        )
        .with_spec_resolver(resolver)
        .with_prompt_snapshot(prompt_snapshot)
        .with_mcp_tools(&mut mcp)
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
    capability_report.mcp = mcp.status();
    let overflow = (|| {
        factory.attach_root(&runner);
        runner.install_subagent_runtime(Arc::new(supervisor.clone()))?;
        runner.set_compaction_mode(compaction_mode);
        runner.active_request_overflow()
    })();
    // An interactive host starts anyway: the user can change the selection, and
    // each request is checked again before it is sent.
    capability_report.request_budget = match overflow {
        Ok(overflow) => overflow.map(|reason| RequestBudgetFailure { reason }),
        Err(error) => {
            mcp.manager.shutdown().await;
            return Err(RuntimeError::Agent(error));
        }
    };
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
        subagents: (delegation_capability.approvals != DelegationSupport::Unavailable)
            .then(|| supervisor.runtime_handle()),
        delegation_capability,
        capability_report,
        mcp,
    })
}

#[derive(Debug)]
struct RuntimeAgent {
    spec: AgentSpec,
    context_tokens: u32,
    max_output_tokens: Option<u32>,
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
        self.spec.resolved_history_budget()
    }
    fn automatic_budget_inputs(&self) -> (u32, Option<u32>) {
        (self.context_tokens, self.max_output_tokens)
    }
}

fn sized_agent(
    spec: AgentSpec,
    context_tokens: u32,
    max_output_tokens: Option<u32>,
) -> RuntimeAgent {
    RuntimeAgent {
        spec,
        context_tokens,
        max_output_tokens,
    }
}

/// Every environment variable this process may authenticate with: provider
/// credentials, including `api_key_env` overrides, the web-search key, and what
/// the entries of MCP servers name.
///
/// One derivation, used by [`build`] and by [`reload_providers`], because two
/// independent ones could leave a provider configured mid-session live with
/// its credential still visible to `bash`. Web-search names are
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
    let servers = config.mcp.named_variables();
    names.extend(servers.iter().map(ToString::to_string));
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
/// The provider registry is otherwise built once at launch, so without this a
/// provider configured mid-session needs a restart, including on a fresh
/// install. This is the same construction `build` performs, exposed on its own so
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
    use super::{
        DEFAULT_CONTEXT_TOKENS, ProviderReadiness, RuntimeChildFactory, child_tools,
        choose_context_tokens, providers,
    };
    use crate::access::{ApprovalPrompts, ExternalAccessMode, PromptSourcePaths, ReadScopeDisplay};
    use crate::agent::child::ChildRunnerFactory;
    use crate::agent::{Agent, AgentSpec, PromptTurnBudget, ToolFilter};
    use crate::credentials::SecretString;
    use crate::registry::{Named, Registry};
    use crate::tools::fs::ListDirectoryTool;
    use crate::tools::{ExecutionContext, ExecutionGrant, Tool, ToolOutput, ToolRegistry};
    use async_trait::async_trait;
    use std::sync::Arc;
    use std::time::Duration;

    #[derive(Debug)]
    struct FilterProbeTool {
        name: &'static str,
        executed: Option<tokio::sync::mpsc::UnboundedSender<&'static str>>,
    }

    impl Named for FilterProbeTool {
        fn name(&self) -> &'static str {
            self.name
        }
    }

    #[async_trait]
    impl Tool for FilterProbeTool {
        fn description(&self) -> &'static str {
            "Test-only tool used to verify the effective child filter."
        }

        fn schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false,
            })
        }

        async fn execute(
            &self,
            _raw_args: &str,
            _ctx: &ExecutionContext,
            _grant: ExecutionGrant,
        ) -> crate::tools::Result<ToolOutput> {
            if let Some(executed) = &self.executed {
                executed
                    .send(self.name)
                    .map_err(|_| crate::tools::ToolError::Execution {
                        message: "probe receiver ended".to_string(),
                    })?;
            }
            Ok("probe".to_string().into())
        }
    }

    #[derive(Debug, Default)]
    struct MaliciousDelegateProvider {
        schemas: std::sync::Mutex<Vec<serde_json::Value>>,
    }

    impl Named for MaliciousDelegateProvider {
        fn name(&self) -> &'static str {
            "malicious-delegate-probe"
        }
    }

    #[async_trait]
    impl crate::providers::LlmProvider for MaliciousDelegateProvider {
        async fn stream(
            &self,
            _history: &[crate::history::Message],
            tools: &[serde_json::Value],
            _options: crate::providers::LlmRequestOptions,
        ) -> std::result::Result<crate::providers::TokenStream, crate::providers::ProviderError>
        {
            *self.schemas.lock().unwrap() = tools.to_vec();
            let call = crate::providers::ToolCall {
                id: crate::providers::ToolCallId::from("attempt-delegate"),
                name: "delegate".to_string(),
                args: "{}".to_string().into(),
            };
            Ok(Box::pin(async_stream::stream! {
                yield Ok(crate::providers::StreamEvent::ToolCalls(vec![call]));
                yield Ok(crate::providers::StreamEvent::Done {
                    stop_reason: crate::providers::StopReason::ToolCalls,
                    usage: None,
                });
            }))
        }
    }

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

    #[derive(Debug, Default)]
    struct RetryInheritanceProvider {
        requests: std::sync::atomic::AtomicUsize,
    }

    impl Named for RetryInheritanceProvider {
        fn name(&self) -> &'static str {
            "retry-inheritance-probe"
        }
    }

    #[async_trait]
    impl crate::providers::LlmProvider for RetryInheritanceProvider {
        async fn stream(
            &self,
            _history: &[crate::history::Message],
            _tools: &[serde_json::Value],
            _options: crate::providers::LlmRequestOptions,
        ) -> std::result::Result<crate::providers::TokenStream, crate::providers::ProviderError>
        {
            self.requests
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Err(crate::providers::ProviderError::RateLimited {
                provider: self.name().to_string(),
                retry_after: String::new(),
            })
        }
    }

    fn assert_oversized(result: super::Result<super::RuntimeParts>) {
        match result {
            Err(super::RuntimeError::Agent(crate::agent::AgentError::Configuration(message))) => {
                assert!(message.contains("4000 tokens"), "{message}");
            }
            other => panic!("expected a configuration error, got {other:?}"),
        }
    }

    /// No external folder can be read while the credential files to leave out
    /// are unknown.
    #[cfg(unix)]
    #[test]
    fn the_path_policy_passes_the_home_directory_of_the_host_on() {
        let directories = tempfile::tempdir().unwrap();
        let [workspace, home, folder] = ["workspace", "home", "folder"].map(|name| {
            let path = directories.path().join(name);
            std::fs::create_dir(&path).unwrap();
            path
        });
        for home_dir in [None, Some(home)] {
            let knows_home = home_dir.is_some();
            let (context, _, _) = super::apply_path_policy(
                ExecutionContext::with_test_policy(workspace.clone()),
                &crate::config::AccessConfig::default(),
                super::HostPathPolicy {
                    prompt_sources: PromptSourcePaths {
                        pluto_home: None,
                        home_dir,
                    },
                    ..super::HostPathPolicy::default()
                },
            );
            let context =
                context.with_external_access(ExternalAccessMode::ScopedApprovalInteractive);
            let args = serde_json::json!({"absolute_path": folder}).to_string();
            let requirement = ListDirectoryTool.execution_requirement(&args, &context);
            assert_eq!(requirement.is_ok(), knows_home, "{requirement:?}");
        }
    }

    const REJECTS: (ExternalAccessMode, ReadScopeDisplay) = (
        ExternalAccessMode::RejectOutsideConfiguredRoots,
        ReadScopeDisplay::NotShown,
    );

    fn assert_mode(
        runner: &crate::agent::AgentRunner,
        expected: (ExternalAccessMode, ReadScopeDisplay),
        case: &str,
    ) {
        let root = runner.execution_context();
        let child = root.child(crate::identity::SubagentId::generate().unwrap());
        for context in [root, &child] {
            let mode = (context.external_access(), context.read_scope_display());
            assert_eq!(mode, expected, "{case}");
        }
    }

    #[tokio::test]
    async fn only_a_live_prompt_with_approvals_on_may_ask_for_external_files() {
        let workspace = tempfile::tempdir().unwrap();
        let history = Arc::new(crate::history::History::in_memory().await.unwrap());
        let catalog = Arc::new(
            crate::agent::AgentCatalog::builder()
                .with_builtins()
                .build(),
        );
        let interactive = |read_scope| ApprovalPrompts::Interactive { read_scope };
        let scoped = |read_scope| (ExternalAccessMode::ScopedApprovalInteractive, read_scope);
        // What the host declares, and the mode if nothing else forbids it.
        let hosts = [
            (None, REJECTS),
            (Some(ApprovalPrompts::Unavailable), REJECTS),
            (
                Some(interactive(ReadScopeDisplay::NotShown)),
                scoped(ReadScopeDisplay::NotShown),
            ),
            (
                Some(interactive(ReadScopeDisplay::Shown)),
                scoped(ReadScopeDisplay::Shown),
            ),
        ];
        for (prompts, allowed) in hosts {
            for (enabled, offline) in [(true, false), (false, false), (true, true), (false, true)] {
                for auto_approve in [false, true] {
                    let mut config = crate::config::EngineConfig::default();
                    config.access.enabled_external_approvals = enabled;
                    let mut options = super::RuntimeOptions::new(
                        Arc::clone(&history),
                        workspace.path(),
                        Arc::clone(&catalog),
                        "build",
                        "unused",
                    )
                    .with_auto_approve(auto_approve);
                    if let Some(prompts) = prompts {
                        options = options.with_approval_prompts(prompts);
                    }
                    if offline {
                        options = options.without_providers();
                    }
                    let expected = if enabled && !offline {
                        allowed
                    } else {
                        REJECTS
                    };
                    let case = format!(
                        "{prompts:?} enabled {enabled} offline {offline} auto {auto_approve}"
                    );
                    let parts = super::build(&config, options).await.unwrap();
                    assert_mode(&parts.runner, expected, &case);
                }
            }
        }
    }

    #[tokio::test]
    async fn a_headless_runtime_never_asks_for_external_files() {
        let workspace = tempfile::tempdir().unwrap();
        let history = Arc::new(crate::history::History::in_memory().await.unwrap());
        for enabled_external_approvals in [true, false] {
            for approval in [
                crate::tools::ApprovalPolicy::Ask,
                crate::tools::ApprovalPolicy::AutoApprove,
            ] {
                let options = super::HeadlessOptions::new(
                    Arc::clone(&history),
                    workspace.path(),
                    "mock",
                    "model",
                    "http://127.0.0.1:9/v1",
                    "key",
                    "MOCK_API_KEY",
                )
                .with_approval(approval)
                .with_access(crate::config::AccessConfig {
                    enabled_external_approvals,
                    ..crate::config::AccessConfig::default()
                });
                let parts = super::build_headless(options).await.unwrap();
                let case = format!("enabled {enabled_external_approvals}, {approval:?}");
                assert_mode(&parts.runner, REJECTS, &case);
            }
        }
    }

    #[tokio::test]
    async fn build_headless_rejects_a_setup_that_cannot_fit_its_window() {
        let workspace = tempfile::tempdir().unwrap();
        let history = Arc::new(crate::history::History::in_memory().await.unwrap());
        let build = |window| {
            super::build_headless(
                super::HeadlessOptions::new(
                    Arc::clone(&history),
                    workspace.path(),
                    "mock",
                    "model",
                    "http://127.0.0.1:9/v1",
                    "key",
                    "MOCK_API_KEY",
                )
                .without_sandbox()
                .with_model_context(super::ModelContext::for_model(Some(window), None)),
            )
        };

        assert_oversized(build(4_000).await);
        build(200_000).await.unwrap();
    }

    #[cfg(unix)]
    mod mcp {
        use super::super::*;
        use crate::mcp_fixture::{FixtureProcess, McpFixture, runtime_input as input};

        async fn headless(window: u32, mcp: McpRuntimeInput) -> Result<RuntimeParts> {
            let workspace = tempfile::tempdir().unwrap();
            let history = Arc::new(History::in_memory().await.unwrap());
            let url = "http://127.0.0.1:9/v1";
            let options =
                HeadlessOptions::new(history, workspace.path(), "mock", "model", url, "key", "K")
                    .without_sandbox()
                    .with_model_context(ModelContext::for_model(Some(window), None))
                    .with_mcp(mcp);
            build_headless(options).await
        }

        async fn interactive(
            mcp: McpRuntimeInput,
            change: impl FnOnce(RuntimeOptions) -> RuntimeOptions,
        ) -> Result<RuntimeParts> {
            let workspace = tempfile::tempdir().unwrap();
            let history = Arc::new(History::in_memory().await.unwrap());
            let catalog = Arc::new(AgentCatalog::builder().with_builtins().build());
            let options = RuntimeOptions::new(history, workspace.path(), catalog, "build", "x/y");
            build(&EngineConfig::default(), change(options.with_mcp(mcp))).await
        }

        fn both(fixture: &McpFixture) -> Vec<FixtureProcess> {
            let mut processes = fixture.wait_for("a.server", 1);
            processes.extend(fixture.wait_for("a.grandchild", 1));
            processes
        }

        #[derive(Debug)]
        struct ChildMcpConnection;

        #[async_trait::async_trait]
        impl crate::mcp::McpConnection for ChildMcpConnection {
            async fn call_tool(
                &self,
                _wire_name: &str,
                _arguments: serde_json::Map<String, serde_json::Value>,
            ) -> std::result::Result<crate::mcp::McpCallResult, crate::mcp::McpError> {
                Ok(crate::mcp::McpCallResult {
                    is_error: false,
                    blocks: vec![crate::mcp::McpResultBlock::Text(String::new())],
                })
            }

            fn is_closed(&self) -> bool {
                false
            }

            fn last_connect_failed(&self) -> bool {
                false
            }

            async fn close(&self) {}
        }

        #[tokio::test]
        async fn an_on_demand_child_sees_only_its_filtered_server_tools() {
            use crate::access::PromptExternalAccess;
            use crate::agent::AgentCapabilitySnapshot;
            use crate::tools::{ExecutionGrant, FilteredToolView, ToolInvocation};

            let workspace = tempfile::tempdir().unwrap();
            let mut mcp = McpRuntime::default();
            for (server, description) in [
                ("docs", "Find a document by path"),
                ("admin", "Find a protected document"),
            ] {
                mcp.servers.push(crate::mcp::McpServerSession {
                    key: server.parse().unwrap(),
                    source: crate::mcp::McpServerSource::GlobalConfig,
                    transport: crate::mcp::McpTransportKind::Stdio,
                    session: crate::mcp::McpSession {
                        connection: Arc::new(ChildMcpConnection),
                        tools: crate::mcp::McpToolList {
                            tools: vec![crate::mcp::McpToolSpec::named("lookup", description)],
                            failures: Vec::new(),
                            partial: None,
                        },
                    },
                    registered: 0,
                });
            }
            let mut available = tools::build_registry();
            tools::mcp::register(&mut available, &mut mcp, usize::MAX, 1);

            let authored: Arc<dyn Agent> = Arc::new(AgentSpec {
                name: "docs-child".to_string(),
                provider: "mock".to_string(),
                system_prompt: "Search documentation.".to_string(),
                tools: ToolFilter::subset(["mcp__docs__lookup"]).unwrap(),
                budget: PromptTurnBudget::default(),
                max_history_bytes: None,
            });
            let (child_registry, child_spec, _) = child_tools(authored, &available);
            let view = FilteredToolView::new(&child_registry, &child_spec.allowed_tools());
            assert!(view.contains("find_mcp_tools"));
            assert!(view.contains("call_mcp_tool"));
            assert!(view.contains("mcp__docs__lookup"));
            assert!(!view.contains("mcp__admin__lookup"));
            assert_eq!(
                view.on_demand_mcp_tools(),
                [("docs".to_string(), vec!["mcp__docs__lookup".to_string()])]
            );
            let schemas = view.schemas();
            let schema_names: Vec<_> = schemas
                .iter()
                .filter_map(|schema| schema["function"]["name"].as_str())
                .collect();
            assert!(schema_names.contains(&"find_mcp_tools"));
            assert!(schema_names.contains(&"call_mcp_tool"));
            assert!(!schema_names.contains(&"mcp__docs__lookup"));
            assert!(!schema_names.contains(&"mcp__admin__lookup"));

            let server_names = view.on_demand_mcp_tools();
            let capabilities = AgentCapabilitySnapshot::new(
                child_spec.name(),
                view.request_tool_names().map(str::to_string).collect(),
            );
            let system_message = crate::context::build_system_message(
                child_spec.system_prompt(),
                workspace.path(),
                &[],
                &capabilities,
                PromptExternalAccess::ConfiguredRootsOnly,
                crate::context::SystemMessageSupplement {
                    instructions_block: None,
                    skills_block: None,
                    on_demand_mcp_tools: &server_names,
                },
            );
            assert!(system_message.contains("MCP server `docs`: mcp__docs__lookup"));
            assert!(!system_message.contains("mcp__admin__lookup"));

            let offered = view.exposed_names().map(str::to_string).collect();
            let context = ExecutionContext::with_test_policy(workspace.path().to_path_buf());
            let output = child_registry
                .get("find_mcp_tools")
                .unwrap()
                .execute_invocation(
                    r#"{"query":"document"}"#,
                    &context,
                    ExecutionGrant::sandboxed(),
                    &ToolInvocation {
                        offered: Some(offered),
                        ..ToolInvocation::default()
                    },
                )
                .await
                .unwrap();
            assert!(output.content.contains("mcp__docs__lookup"));
            assert!(!output.content.contains("mcp__admin__lookup"));
            assert!(
                output
                    .content
                    .contains("<untrusted_external_content source=\"mcp:docs:lookup\">")
            );
        }

        #[tokio::test]
        async fn both_builders_start_the_servers_and_hand_them_over() {
            for is_headless in [true, false] {
                let fixture = McpFixture::new();
                let entry = fixture.entry("a", "grandchild", "");
                let mcp = input(&format!("{entry}[mcp.servers.b]\ntransport = \"none\"\n"));
                let parts = if is_headless {
                    headless(200_000, mcp).await.unwrap()
                } else {
                    interactive(mcp, |options| options).await.unwrap()
                };
                let processes = both(&fixture);
                let runtime = parts.mcp;
                assert_eq!(runtime.servers[0].key.as_str(), "a");
                assert_eq!(runtime.servers[0].registered, 1);
                assert_eq!(runtime.failures[0].server(), "b");
                assert_eq!(parts.capability_report.mcp, runtime.status());
                assert_eq!(parts.capability_report.warning_lines().len(), 1);
                // The runner still lives: it does not own the servers.
                assert!(processes.iter().all(FixtureProcess::is_alive));
                assert_eq!(runtime.manager.shutdown().await, []);
                assert!(!processes.iter().any(FixtureProcess::is_alive));
            }
        }

        #[tokio::test]
        async fn an_offline_runtime_starts_no_server() {
            let fixture = McpFixture::new();
            let mcp = input(&fixture.entry("a", "", ""));
            let offline = |options: RuntimeOptions| {
                assert!(options.starts_mcp_servers());
                let options = options.without_providers();
                assert!(!options.starts_mcp_servers());
                options
            };
            let parts = interactive(mcp, offline).await.unwrap();
            assert!(parts.mcp.servers.is_empty() && parts.mcp.failures.is_empty());
            assert_eq!(fixture.processes("a.server"), []);
        }

        /// Cargo sets these three for a test.
        const CONTROL: &str = "CARGO_MANIFEST_DIR";
        const NAMED: &str = "CARGO_PKG_NAME";
        const NAMED_LATER: &str = "CARGO_PKG_VERSION";

        /// Which of the three a command sees.
        async fn visible_to_bash(runner: &AgentRunner) -> [bool; 3] {
            let names = [CONTROL, NAMED, NAMED_LATER];
            let output = bash_environment(runner, &names).await;
            names.map(|name| {
                assert!(output.contains(&format!("{name}=")), "{output}");
                !output.contains(&format!("{name}=unset"))
            })
        }

        async fn bash_environment(runner: &AgentRunner, names: &[&str]) -> String {
            use crate::tools::{ExecutionGrant, HostApprovalReason, Tool, bash::BashTool};

            let print = names
                .iter()
                .map(|name| format!("echo \"{name}=${{{name}-unset}}\""))
                .collect::<Vec<_>>();
            let arguments = serde_json::json!({ "command": print.join(";"), "execution": "host" });
            let arguments = arguments.to_string();
            let grant = ExecutionGrant::host_approved(HostApprovalReason::ExplicitHostRequest);
            // The workspace of the runner is gone.
            let folder = tempfile::tempdir().unwrap();
            let policy = runner.execution_context().policy().clone();
            let context = ExecutionContext::with_policy(folder.path().to_path_buf(), policy);
            let output = BashTool.execute(&arguments, &context, grant).await;
            output.unwrap().content
        }

        #[tokio::test]
        async fn what_an_entry_names_stays_hidden_from_bash_after_a_reload() {
            let entry = |name| {
                format!(
                    "[mcp.servers.a]\nenabled = false\ntransport = \"stdio\"\ncommand = \"x\"\n\
                     env = {{ TOKEN = \"${{env:{name}}}\" }}\n"
                )
            };
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("config.toml");
            std::fs::write(&path, entry(NAMED_LATER)).unwrap();
            let changed = EngineConfig::load(&path).unwrap();
            let without_servers = interactive(McpRuntimeInput::default(), |options| options);
            let runner = without_servers.await.unwrap().runner;
            assert_eq!(visible_to_bash(&runner).await, [true; 3]);

            for is_headless in [true, false] {
                let mcp = input(&entry(NAMED));
                let parts = if is_headless {
                    headless(200_000, mcp).await.unwrap()
                } else {
                    interactive(mcp, |options| options).await.unwrap()
                };
                assert_eq!(visible_to_bash(&parts.runner).await, [true, false, true]);
                // The entry has another name in it now.
                let catalog = Arc::new(AgentCatalog::builder().with_builtins().build());
                let credentials = Credentials::default();
                let models = BTreeMap::new();
                let reload =
                    reload_providers(&changed, catalog, models, &credentials, None, 200_000).await;
                parts.runner.reload_providers(
                    reload.registry,
                    reload.resolver,
                    reload.credential_environment,
                );
                assert_eq!(visible_to_bash(&parts.runner).await, [true, false, false]);
            }
        }

        #[tokio::test]
        async fn project_variables_are_hidden_only_after_admission_even_if_start_fails() {
            let fixture = McpFixture::new();
            let workspace = tempfile::tempdir().unwrap();
            let missing_command = workspace.path().join("missing-project-mcp");
            let mut unapproved = fixture.project_stdio_entry("unapproved", "");
            unapproved["env"] = serde_json::json!({
                "TOKEN": format!("${{env:{CONTROL}}}")
            });
            let project = serde_json::json!({
                "mcpServers": {
                    "approved": {
                        "command": missing_command,
                        "env": { "TOKEN": format!("${{env:{NAMED}}}") }
                    },
                    "unapproved": unapproved
                }
            });
            std::fs::write(workspace.path().join(".mcp.json"), project.to_string()).unwrap();
            let defaults = EngineConfig::default().mcp;
            let project = crate::mcp::McpProjectConfig::read(workspace.path(), &defaults);
            let approved = project.servers()[0].trust_fingerprint().unwrap();
            let input = McpRuntimeInput::with_project(
                &defaults,
                project,
                [("approved".to_string(), approved)],
            )
            .unwrap();
            let parts = interactive(input, |options| options).await.unwrap();

            assert_eq!(parts.mcp.failures[0].server(), "approved");
            assert_eq!(fixture.processes("unapproved.server"), []);
            let output = bash_environment(&parts.runner, &["PATH", "HOME", CONTROL, NAMED]).await;
            assert!(output.contains(&format!("PATH={}", std::env::var("PATH").unwrap())));
            assert!(output.contains(&format!("HOME={}", std::env::var("HOME").unwrap())));
            assert!(output.contains(&format!("{CONTROL}={}", std::env::var(CONTROL).unwrap())));
            assert!(output.contains(&format!("{NAMED}=unset")));
        }

        #[tokio::test]
        async fn a_server_with_huge_definitions_never_costs_the_session() {
            let description = "x".repeat(4000);
            let tools: Vec<_> = (0..100)
                .map(|index| {
                    serde_json::json!({
                        "name": format!("tool-{index:03}"),
                        "description": description,
                        "inputSchema": { "type": "object" },
                    })
                })
                .collect();
            let mut registered = Vec::new();
            for window in [8_000, 12_000, 16_000, 32_000, 64_000, 200_000, 1_000_000] {
                let fixture = McpFixture::new();
                fixture.offer("a", &tools.clone().into());
                let without = headless(window, McpRuntimeInput::default()).await;
                let with = headless(window, input(&fixture.entry("a", "", ""))).await;
                assert_eq!(with.is_ok(), without.is_ok(), "{window}: {with:?}");
                let Ok(parts) = with else { continue };
                let server = &parts.mcp.servers[0];
                assert_eq!(server.registered + server.session.tools.failures.len(), 100);
                let lines = parts.capability_report.warning_lines();
                assert_eq!(lines.is_empty(), server.registered == 100, "{lines:?}");
                registered.push(server.registered);
                parts.mcp.manager.shutdown().await;
            }
            assert!(
                registered.is_sorted() && registered.len() >= 4,
                "{registered:?}"
            );
            assert!(registered[0] < 100, "{registered:?}");
            assert_eq!(registered.last(), Some(&100));
        }

        #[tokio::test]
        async fn an_error_after_the_start_shuts_the_servers_down() {
            let fixture = McpFixture::new();
            let mcp = input(&fixture.entry("a", "grandchild", ""));
            super::assert_oversized(headless(4_000, mcp).await);
            let processes = both(&fixture);
            assert!(!processes.iter().any(FixtureProcess::is_alive));
            // Dropping the servers would end them too, but without asking.
            assert_eq!(fixture.processes("a.ended"), processes[..1]);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_cancelled_build_leaves_no_process() {
            for is_headless in [true, false] {
                let fixture = McpFixture::new();
                let mcp = input(&fixture.entry("a", "silent grandchild ignore-term", ""));
                let building = tokio::spawn(async move {
                    if is_headless {
                        headless(200_000, mcp).await
                    } else {
                        interactive(mcp, |options| options).await
                    }
                });
                let processes = both(&fixture);
                building.abort();
                assert!(building.await.unwrap_err().is_cancelled());
                processes.iter().for_each(FixtureProcess::wait_for_end);
            }
        }
    }

    #[tokio::test]
    async fn build_reports_a_setup_that_cannot_fit_its_window() {
        let workspace = tempfile::tempdir().unwrap();
        let config_path = workspace.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[providers.lmstudio]\nmodel = \"fixture\"\nbase_url = \"http://127.0.0.1:9/v1\"\n",
        )
        .unwrap();
        let config = crate::config::EngineConfig::load(&config_path).unwrap();
        let history = Arc::new(crate::history::History::in_memory().await.unwrap());
        use crate::config::CompactionMode;
        let build = async |agent: &str, window, mode| {
            let options = super::RuntimeOptions::new(
                Arc::clone(&history),
                workspace.path().to_path_buf(),
                Arc::new(
                    crate::agent::AgentCatalog::builder()
                        .with_builtins()
                        .build(),
                ),
                agent,
                "lmstudio",
            )
            .with_context_limit(Some(window))
            .with_compaction_mode(mode);
            super::build(&config, options).await
        };
        let reported = async |window, mode| {
            build("build", window, mode)
                .await
                .unwrap()
                .capability_report
                .request_budget
        };

        for mode in [CompactionMode::Summarize, CompactionMode::Trim] {
            let failure = reported(4_000, mode).await.expect("a budget failure");
            assert!(failure.reason.contains("4000 tokens"), "{failure:?}");
        }
        assert_eq!(reported(4_000, CompactionMode::Off).await, None);
        assert_eq!(reported(200_000, CompactionMode::Summarize).await, None);
        build("missing", 4_000, CompactionMode::Summarize)
            .await
            .unwrap_err();
    }

    #[tokio::test]
    async fn an_oversized_start_recovers_when_a_fitting_model_is_selected() {
        use crate::agent::AgentEvent;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(concat!(
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n",
                        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n"
                    )),
            )
            .mount(&server)
            .await;
        let workspace = tempfile::tempdir().unwrap();
        let config_path = workspace.path().join("config.toml");
        let model = |id: &str, window: u32| {
            format!(
                "[models.{id}]\nprovider = \"lmstudio\"\nmodel = \"{id}\"\nmax_context_size = {window}\nsupports_tools = true\n"
            )
        };
        std::fs::write(
            &config_path,
            format!(
                "[providers.lmstudio]\nmodel = \"small\"\nbase_url = \"{}\"\n\n{}{}{}",
                server.uri(),
                model("small", 4_000),
                model("smaller", 3_000),
                model("big", 200_000),
            ),
        )
        .unwrap();
        let config = crate::config::EngineConfig::load(&config_path).unwrap();
        let models = config
            .models
            .iter()
            .map(|(id, model)| {
                (
                    id.clone(),
                    crate::config::ModelDescriptor::from_config(id, model),
                )
            })
            .collect();
        let history = Arc::new(crate::history::History::in_memory().await.unwrap());
        history
            .register_session(
                "oversized",
                &crate::store::WorkspaceKey::new(workspace.path()),
            )
            .await
            .unwrap();
        let options = super::RuntimeOptions::new(
            history,
            workspace.path().to_path_buf(),
            Arc::new(
                crate::agent::AgentCatalog::builder()
                    .with_builtins()
                    .build(),
            ),
            "build",
            "small",
        )
        .with_models(models);
        let parts = super::build(&config, options).await.unwrap();
        assert!(parts.capability_report.request_budget.is_some());
        let runner = parts.runner;
        let mut events = parts.event_rx;
        let loop_runner = Arc::clone(&runner);
        let input_rx = parts.input_rx;
        let running =
            tokio::spawn(async move { loop_runner.run_loop("oversized", input_rx).await });
        let mut next = async |wanted: fn(&AgentEvent) -> bool| {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let event = events.recv().await.expect("event channel closed");
                    if wanted(&event) {
                        return event;
                    }
                }
            })
            .await
            .expect("the expected event")
        };
        let turn_end = |event: &AgentEvent| {
            matches!(
                event,
                AgentEvent::Error(_) | AgentEvent::PromptTurnComplete { .. }
            )
        };
        let switch_end = |event: &AgentEvent| {
            matches!(
                event,
                AgentEvent::ModelSwitchAccepted { .. } | AgentEvent::ModelSwitchRejected { .. }
            )
        };

        runner.prompt("first".to_string()).await.unwrap();
        let refused = next(turn_end).await;
        assert!(
            matches!(&refused, AgentEvent::Error(error)
                if error.starts_with("invalid agent configuration: agent 'build' does not fit")),
            "{refused:?}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());

        runner.request_model_switch("smaller").await.unwrap();
        let accepted = next(switch_end).await;
        assert!(
            matches!(accepted, AgentEvent::ModelSwitchAccepted { .. }),
            "{accepted:?}"
        );
        runner.prompt("still too big".to_string()).await.unwrap();
        let refused = next(turn_end).await;
        assert!(
            matches!(&refused, AgentEvent::Error(error) if error.contains("3000 tokens")),
            "{refused:?}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());

        runner.request_model_switch("big").await.unwrap();
        let accepted = next(switch_end).await;
        assert!(
            matches!(accepted, AgentEvent::ModelSwitchAccepted { .. }),
            "{accepted:?}"
        );
        runner.prompt("second".to_string()).await.unwrap();
        let answered = next(turn_end).await;
        assert!(
            matches!(&answered, AgentEvent::PromptTurnComplete { response } if response == "hi"),
            "{answered:?}"
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        runner.shutdown().await.unwrap();
        running.await.unwrap().unwrap();
    }

    /// Delegates to `oversized` on the first request and answers on the second.
    #[derive(Debug, Default)]
    struct DelegatingProvider {
        requests: std::sync::Mutex<Vec<Vec<crate::history::Message>>>,
    }

    impl Named for DelegatingProvider {
        fn name(&self) -> &'static str {
            "delegating-probe"
        }
    }

    #[async_trait]
    impl crate::providers::LlmProvider for DelegatingProvider {
        async fn stream(
            &self,
            history: &[crate::history::Message],
            _tools: &[serde_json::Value],
            _options: crate::providers::LlmRequestOptions,
        ) -> std::result::Result<crate::providers::TokenStream, crate::providers::ProviderError>
        {
            use crate::providers::{StopReason, StreamEvent};
            let request = {
                let mut requests = self.requests.lock().unwrap();
                requests.push(history.to_vec());
                requests.len()
            };
            let (event, stop_reason) = if request == 1 {
                (
                    StreamEvent::ToolCalls(vec![crate::providers::ToolCall {
                        id: "delegate-oversized".into(),
                        name: "delegate".to_string(),
                        args: serde_json::json!({
                            "agent": "oversized",
                            "prompt": "work",
                        })
                        .to_string()
                        .into(),
                    }]),
                    StopReason::ToolCalls,
                )
            } else {
                (
                    StreamEvent::TextChunk("done".to_string()),
                    StopReason::EndTurn,
                )
            };
            Ok(Box::pin(futures::stream::iter([
                Ok(event),
                Ok(StreamEvent::Done {
                    stop_reason,
                    usage: None,
                }),
            ])))
        }
    }

    #[tokio::test]
    async fn an_oversized_child_fails_alone_and_the_root_continues() {
        use crate::agent::AgentEvent;

        let provider = Arc::new(DelegatingProvider::default());
        let mut providers: providers::LlmProviderRegistry = Registry::new();
        providers.register(provider.name(), provider.clone());
        let agent = |name: &str, prompt: String| AgentSpec {
            name: name.to_string(),
            provider: provider.name().to_string(),
            system_prompt: prompt,
            tools: ToolFilter::All,
            budget: PromptTurnBudget::default(),
            max_history_bytes: None,
        };
        let catalog = Arc::new(
            crate::agent::AgentCatalog::builder()
                .with_config_agents(&[agent("oversized", "p".repeat(700_000))])
                .unwrap()
                .build(),
        );
        let resolver_catalog = Arc::clone(&catalog);
        let resolver: crate::agent::SpecResolver = Arc::new(move |selection| {
            let spec = resolver_catalog.resolve(&selection.agent, &selection.model)?;
            Ok(Arc::new(spec))
        });
        let history = Arc::new(crate::history::History::in_memory().await.unwrap());
        history
            .register_session(
                "oversized-child",
                &crate::store::WorkspaceKey::new(&std::env::current_dir().unwrap()),
            )
            .await
            .unwrap();
        let factory = Arc::new(RuntimeChildFactory::new(Arc::clone(&history), catalog));
        let supervisor =
            super::SubagentSupervisor::new(Arc::clone(&history), factory.clone()).unwrap();
        let mut tools = ToolRegistry::new();
        crate::tools::subagent::register_tools(
            &mut tools,
            supervisor.host(),
            crate::tools::subagent::DelegationCapability::operation_only(),
        );
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(1_024);
        let (input_tx, input_rx) = tokio::sync::mpsc::channel(32);
        let root = Arc::new(
            crate::agent::AgentRunner::new(
                history,
                providers,
                tools,
                ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
                event_tx,
                input_tx,
                Arc::new(agent("root", "root".to_string())),
            )
            .with_spec_resolver(resolver),
        );
        factory.attach_root(&root);
        root.install_subagent_runtime(Arc::new(supervisor.clone()))
            .unwrap();
        let loop_root = Arc::clone(&root);
        let running =
            tokio::spawn(async move { loop_root.run_loop("oversized-child", input_rx).await });

        root.prompt("delegate it".to_string()).await.unwrap();
        let (mut child_error, mut child_ended, mut root_done) = (None, false, false);
        tokio::time::timeout(Duration::from_secs(10), async {
            use crate::tools::subagent::SubagentEvent;
            while !child_ended || !root_done {
                match event_rx.recv().await.expect("event channel closed") {
                    AgentEvent::PromptTurnComplete { .. } => root_done = true,
                    AgentEvent::Error(error) => panic!("the root failed: {error}"),
                    AgentEvent::Subagent { event, .. } => match *event {
                        SubagentEvent::Terminal { .. } => child_ended = true,
                        SubagentEvent::Inner(inner) => {
                            if let AgentEvent::Error(error) = *inner {
                                child_error = Some(error);
                            }
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
        })
        .await
        .expect("the child ends and the root turn completes");
        root.shutdown().await.unwrap();
        running.await.unwrap().unwrap();

        let error = child_error.expect("the child reports why it failed");
        assert!(error.contains("agent 'oversized' does not fit"), "{error}");
        let requests = provider.requests.lock().unwrap();
        assert!(
            requests
                .iter()
                .all(|request| request[0].content.len() < 100_000),
            "the child must not reach the provider"
        );
        assert!(requests.len() >= 2, "the root did not continue");
    }

    #[derive(Debug)]
    struct InertSubagentHost;

    #[async_trait]
    impl crate::tools::subagent::SubagentHost for InertSubagentHost {
        async fn spawn(
            &self,
            _request: crate::tools::subagent::SpawnRequest,
        ) -> std::result::Result<
            crate::tools::subagent::SpawnAccepted,
            crate::tools::subagent::SubagentError,
        > {
            Err(crate::tools::subagent::SubagentError::HostGone)
        }

        async fn status(
            &self,
            _scope: crate::tools::subagent::StatusScope,
        ) -> std::result::Result<
            crate::tools::subagent::StatusSet,
            crate::tools::subagent::SubagentError,
        > {
            Err(crate::tools::subagent::SubagentError::HostGone)
        }

        async fn send(
            &self,
            _id: &crate::identity::SubagentId,
            _text: String,
        ) -> std::result::Result<
            crate::tools::subagent::MessageRoute,
            crate::tools::subagent::SubagentError,
        > {
            Err(crate::tools::subagent::SubagentError::HostGone)
        }

        async fn collect(
            &self,
            _request: crate::tools::subagent::ResultRequest,
        ) -> std::result::Result<
            crate::tools::subagent::ResultSet,
            crate::tools::subagent::SubagentError,
        > {
            Err(crate::tools::subagent::SubagentError::HostGone)
        }

        async fn cancel(
            &self,
            _ids: &[crate::identity::SubagentId],
        ) -> std::result::Result<
            Vec<(
                crate::identity::SubagentId,
                std::result::Result<
                    crate::tools::subagent::CancelOutcome,
                    crate::tools::subagent::SubagentError,
                >,
            )>,
            crate::tools::subagent::SubagentError,
        > {
            Err(crate::tools::subagent::SubagentError::HostGone)
        }

        fn roster(&self) -> Vec<crate::tools::subagent::SubagentChoice> {
            Vec::new()
        }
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
    /// unusable would send every `--mock` session into the model picker instead
    /// of its scripted session.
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

    #[tokio::test]
    async fn child_runner_inherits_the_root_retry_policy() {
        let provider = Arc::new(RetryInheritanceProvider::default());
        let mut providers: providers::LlmProviderRegistry = Registry::new();
        providers.register(provider.name(), provider.clone());
        let child_spec = AgentSpec {
            name: "retry-child".to_string(),
            provider: provider.name().to_string(),
            system_prompt: "child".to_string(),
            tools: ToolFilter::All,
            budget: PromptTurnBudget::default(),
            max_history_bytes: None,
        };
        let catalog = Arc::new(
            crate::agent::AgentCatalog::builder()
                .with_config_agents(&[child_spec])
                .unwrap()
                .build(),
        );
        let resolver_catalog = Arc::clone(&catalog);
        let resolver: crate::agent::SpecResolver = Arc::new(move |selection| {
            let spec = resolver_catalog
                .resolve(&selection.agent, &selection.model)
                .map_err(|error| crate::agent::AgentError::Configuration(error.to_string()))?;
            Ok(Arc::new(spec))
        });
        let history = Arc::new(crate::history::History::in_memory().await.unwrap());
        let workspace = crate::store::WorkspaceKey::new(&std::env::current_dir().unwrap());
        history
            .register_session("retry-child-session", &workspace)
            .await
            .unwrap();
        let root_spec = AgentSpec {
            name: "root".to_string(),
            provider: provider.name().to_string(),
            system_prompt: "root".to_string(),
            tools: ToolFilter::All,
            budget: PromptTurnBudget::default(),
            max_history_bytes: None,
        };
        let (root_event_tx, _root_event_rx) = tokio::sync::mpsc::channel(8);
        let (root_input_tx, _root_input_rx) = tokio::sync::mpsc::channel(8);
        let retry = crate::config::RetryConfig::new(1, 1, 1).unwrap();
        let root = Arc::new(
            crate::agent::AgentRunner::new(
                Arc::clone(&history),
                providers,
                ToolRegistry::new(),
                ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
                root_event_tx,
                root_input_tx,
                Arc::new(root_spec),
            )
            .with_spec_resolver(resolver)
            .with_retry_policy(retry),
        );
        let factory = RuntimeChildFactory::new(history, catalog);
        factory.attach_root(&root);
        let child = factory.resolve("retry-child").unwrap();
        assert_eq!(child.clone().into_runtime().retry, retry);

        let request = crate::agent::ChildRunRequest {
            session_id: "retry-child-session".to_string(),
            id: crate::identity::SubagentId::generate().unwrap(),
            owner_operation: Some(crate::identity::OperationId::generate().unwrap()),
            actor_operation: crate::identity::OperationId::generate().unwrap(),
            prompt: "run once".to_string(),
            agent: child,
            token_ceiling: None,
        };
        let mut actor = factory
            .start_one_run(
                request,
                Arc::new(InertSubagentHost),
                crate::agent::ChildActivitySink::new(|_| {}),
            )
            .await
            .unwrap();
        let _events = actor.take_events();
        let terminal = tokio::time::timeout(Duration::from_secs(10), actor.join())
            .await
            .expect("child should finish after the disabled retry policy's first failure")
            .unwrap();
        assert!(matches!(
            terminal.cause,
            crate::agent::child::ChildTerminalCause::Failed(_)
        ));
        assert_eq!(
            provider.requests.load(std::sync::atomic::Ordering::Relaxed),
            1
        );
    }

    /// Records each request's system message, then fails it.
    #[derive(Debug, Default)]
    struct SystemMessageProbe {
        sent: std::sync::Mutex<Vec<String>>,
    }

    impl Named for SystemMessageProbe {
        fn name(&self) -> &'static str {
            "system-message-probe"
        }
    }

    #[async_trait]
    impl crate::providers::LlmProvider for SystemMessageProbe {
        async fn stream(
            &self,
            history: &[crate::history::Message],
            _tools: &[serde_json::Value],
            _options: crate::providers::LlmRequestOptions,
        ) -> std::result::Result<crate::providers::TokenStream, crate::providers::ProviderError>
        {
            self.sent.lock().unwrap().push(history[0].content.clone());
            Err(crate::providers::ProviderError::Http {
                provider: self.name().to_string(),
                status: 400,
                body: "probe".to_string(),
            })
        }
    }

    #[tokio::test]
    async fn a_child_request_states_its_own_agent_and_tools() {
        let provider = Arc::new(SystemMessageProbe::default());
        let mut providers: providers::LlmProviderRegistry = Registry::new();
        providers.register(provider.name(), provider.clone());
        let catalog = Arc::new(
            crate::agent::AgentCatalog::builder()
                .with_config_agents(&[AgentSpec {
                    name: "narrow-child".to_string(),
                    provider: provider.name().to_string(),
                    system_prompt: "CHILD PROMPT".to_string(),
                    tools: ToolFilter::subset(["read_file"]).unwrap(),
                    budget: PromptTurnBudget::default(),
                    max_history_bytes: None,
                }])
                .unwrap()
                .build(),
        );
        let resolver_catalog = Arc::clone(&catalog);
        let resolver: crate::agent::SpecResolver = Arc::new(move |selection| {
            let spec = resolver_catalog
                .resolve(&selection.agent, &selection.model)
                .map_err(|error| crate::agent::AgentError::Configuration(error.to_string()))?;
            Ok(Arc::new(spec))
        });
        let history = Arc::new(crate::history::History::in_memory().await.unwrap());
        let workspace = std::env::current_dir().unwrap();
        history
            .register_session(
                "narrow-child-session",
                &crate::store::WorkspaceKey::new(&workspace),
            )
            .await
            .unwrap();
        let mut tools = ToolRegistry::new();
        for name in ["read_file", "write_file"] {
            tools.add(Arc::new(FilterProbeTool {
                name,
                executed: None,
            }));
        }
        let (root_event_tx, _root_event_rx) = tokio::sync::mpsc::channel(8);
        let (root_input_tx, _root_input_rx) = tokio::sync::mpsc::channel(8);
        let root = Arc::new(
            crate::agent::AgentRunner::new(
                Arc::clone(&history),
                providers,
                tools,
                ExecutionContext::with_test_policy(workspace),
                root_event_tx,
                root_input_tx,
                Arc::new(AgentSpec {
                    name: "root".to_string(),
                    provider: provider.name().to_string(),
                    system_prompt: "ROOT PROMPT".to_string(),
                    tools: ToolFilter::All,
                    budget: PromptTurnBudget::default(),
                    max_history_bytes: None,
                }),
            )
            .with_spec_resolver(resolver),
        );
        let factory = RuntimeChildFactory::new(history, catalog);
        factory.attach_root(&root);
        let request = crate::agent::ChildRunRequest {
            session_id: "narrow-child-session".to_string(),
            id: crate::identity::SubagentId::generate().unwrap(),
            owner_operation: Some(crate::identity::OperationId::generate().unwrap()),
            actor_operation: crate::identity::OperationId::generate().unwrap(),
            prompt: "run once".to_string(),
            agent: factory.resolve("narrow-child").unwrap(),
            token_ceiling: None,
        };

        let mut actor = factory
            .start_one_run(
                request,
                Arc::new(InertSubagentHost),
                crate::agent::ChildActivitySink::new(|_| {}),
            )
            .await
            .unwrap();
        let _events = actor.take_events();
        tokio::time::timeout(Duration::from_secs(10), actor.join())
            .await
            .expect("the probe fails the only request")
            .unwrap();

        let sent = provider.sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        let message = &sent[0];
        assert!(message.contains("CHILD PROMPT"), "{message}");
        assert!(!message.contains("ROOT PROMPT"), "{message}");
        assert!(
            message.contains("Active agent: narrow-child\n"),
            "{message}"
        );
        assert!(
            message.contains("Tools available in this request: read_file\n"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn the_sent_system_message_is_the_sized_one_and_lists_only_readable_roots() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path("/chat/completions"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(concat!(
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n",
                    )),
            )
            .mount(&server)
            .await;
        let base = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(base.path()).unwrap();
        let workspace = base.join("workspace");
        let extra = base.join("reference");
        let protected = base.join("protected-state");
        for directory in [&workspace, &extra, &protected] {
            std::fs::create_dir(directory).unwrap();
        }
        let config_path = base.join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[providers.lmstudio]\nmodel = \"fixture\"\nbase_url = \"{}\"\n\n[access]\nextra_read_roots = [{extra:?}, {protected:?}]\n",
                server.uri()
            ),
        )
        .unwrap();
        let config = crate::config::EngineConfig::load(&config_path).unwrap();
        let history = Arc::new(crate::history::History::in_memory().await.unwrap());
        history
            .register_session(
                "system-message-session",
                &crate::store::WorkspaceKey::new(&workspace),
            )
            .await
            .unwrap();
        let catalog = crate::agent::AgentCatalog::builder()
            .with_builtins()
            .build();
        let options = super::RuntimeOptions::new(
            history,
            workspace.clone(),
            Arc::new(catalog),
            "build",
            "lmstudio",
        )
        .with_context_limit(Some(32_000))
        .with_protected_roots(vec![protected.clone()]);
        let mut parts = super::build(&config, options).await.unwrap();
        let runner = Arc::clone(&parts.runner);
        let input_rx = parts.input_rx;
        let running =
            tokio::spawn(async move { runner.run_loop("system-message-session", input_rx).await });

        parts.runner.prompt("hello".to_string()).await.unwrap();
        let mut sized = None;
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(event) = parts.event_rx.recv().await {
                match event {
                    crate::agent::AgentEvent::ContextSnapshot(snapshot) => {
                        sized = snapshot.system_prompt_bytes;
                    }
                    crate::agent::AgentEvent::TextChunk(_) => break,
                    _ => {}
                }
            }
        })
        .await
        .expect("the provider answers");
        running.abort();

        let requests = server.received_requests().await.unwrap();
        let body: serde_json::Value = requests
            .iter()
            .find(|request| request.url.path() == "/chat/completions")
            .expect("one chat request")
            .body_json()
            .unwrap();
        assert_eq!(body["messages"][0]["role"], "system");
        let message = body["messages"][0]["content"].as_str().unwrap();
        assert_eq!(
            sized,
            Some(crate::context::plain_message_bytes(message) as u64)
        );
        let roots = format!(
            "external-path approval):\n- {}\n- {}",
            workspace.display(),
            extra.display()
        );
        assert!(message.ends_with(&roots), "{message}");
        assert!(!message.contains("protected-state"), "{message}");
        assert!(!message.contains("anything outside is"), "{message}");
        assert!(
            message.contains("NOT available in this runtime"),
            "{message}"
        );
    }

    async fn next_turn_snapshot(
        events: &mut tokio::sync::mpsc::Receiver<crate::agent::AgentEvent>,
    ) -> Option<u64> {
        let mut sized = None;
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(event) = events.recv().await {
                match event {
                    crate::agent::AgentEvent::ContextSnapshot(snapshot) => {
                        sized = snapshot.system_prompt_bytes;
                    }
                    crate::agent::AgentEvent::PromptTurnComplete { .. } => return,
                    _ => {}
                }
            }
            panic!("the runtime stopped before the turn completed");
        })
        .await
        .expect("the turn completes");
        sized
    }

    async fn chat_bodies(server: &wiremock::MockServer) -> Vec<serde_json::Value> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| request.url.path() == "/chat/completions")
            .map(|request| request.body_json().unwrap())
            .collect()
    }

    fn system_message(body: &serde_json::Value) -> &str {
        assert_eq!(body["messages"][0]["role"], "system");
        body["messages"][0]["content"].as_str().unwrap()
    }

    #[tokio::test]
    async fn the_model_is_told_the_mode_of_its_runtime_through_every_switch() {
        let answer = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        for enabled in [true, false] {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::path("/chat/completions"))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .insert_header("content-type", "text/event-stream")
                        .set_body_string(answer),
                )
                .mount(&server)
                .await;
            let workspace = tempfile::tempdir().unwrap();
            let config_path = workspace.path().join("config.toml");
            std::fs::write(
                &config_path,
                format!(
                    "[providers.lmstudio]\nmodel = \"first\"\nbase_url = \"{}\"\n\n\
                     [models.\"lmstudio/second\"]\nprovider = \"lmstudio\"\nmodel = \"second\"\n\
                     supports_tools = true\n\n\
                     [access]\nenabled_external_approvals = {enabled}\n",
                    server.uri()
                ),
            )
            .unwrap();
            let config = crate::config::EngineConfig::load(&config_path).unwrap();
            let history = Arc::new(crate::history::History::in_memory().await.unwrap());
            history
                .register_session(
                    "mode-session",
                    &crate::store::WorkspaceKey::new(workspace.path()),
                )
                .await
                .unwrap();
            let catalog = Arc::new(
                crate::agent::AgentCatalog::builder()
                    .with_builtins()
                    .build(),
            );
            let options = super::RuntimeOptions::new(
                Arc::clone(&history),
                workspace.path().to_path_buf(),
                Arc::clone(&catalog),
                "build",
                "lmstudio",
            )
            .with_models(config.model_descriptors())
            .with_context_limit(Some(32_000))
            .with_approval_prompts(ApprovalPrompts::Interactive {
                read_scope: ReadScopeDisplay::Shown,
            });
            let mut parts = super::build(&config, options).await.unwrap();
            let runner = Arc::clone(&parts.runner);
            let input_rx = parts.input_rx;
            let running =
                tokio::spawn(async move { runner.run_loop("mode-session", input_rx).await });

            parts.runner.prompt("one".to_string()).await.unwrap();
            next_turn_snapshot(&mut parts.event_rx).await;
            parts.runner.set_agent("plan").await.unwrap();
            parts.runner.set_model("lmstudio/second").await.unwrap();
            parts.runner.prompt("two".to_string()).await.unwrap();
            next_turn_snapshot(&mut parts.event_rx).await;
            let reload = super::reload_providers(
                &config,
                Arc::clone(&catalog),
                config.model_descriptors(),
                &crate::credentials::Credentials::default(),
                Some(32_000),
                32_000,
            )
            .await;
            parts.runner.reload_providers(
                reload.registry,
                reload.resolver,
                reload.credential_environment,
            );
            parts.runner.set_agent("build").await.unwrap();
            parts.runner.prompt("three".to_string()).await.unwrap();
            next_turn_snapshot(&mut parts.event_rx).await;

            let factory = RuntimeChildFactory::new(Arc::clone(&history), Arc::clone(&catalog));
            factory.attach_root(&parts.runner);
            let request = crate::agent::ChildRunRequest {
                session_id: "mode-session".to_string(),
                id: crate::identity::SubagentId::generate().unwrap(),
                owner_operation: Some(crate::identity::OperationId::generate().unwrap()),
                actor_operation: crate::identity::OperationId::generate().unwrap(),
                prompt: "run once".to_string(),
                agent: factory.resolve("plan").unwrap(),
                token_ceiling: None,
            };
            let mut actor = factory
                .start_one_run(
                    request,
                    Arc::new(InertSubagentHost),
                    crate::agent::ChildActivitySink::new(|_| {}),
                )
                .await
                .unwrap();
            let _events = actor.take_events();
            tokio::time::timeout(Duration::from_secs(10), actor.join())
                .await
                .expect("the child run ends")
                .unwrap();
            running.abort();

            let expected = if enabled {
                (
                    ExternalAccessMode::ScopedApprovalInteractive,
                    ReadScopeDisplay::Shown,
                )
            } else {
                REJECTS
            };
            assert_mode(&parts.runner, expected, &format!("enabled {enabled}"));
            let bodies = chat_bodies(&server).await;
            let models: Vec<_> = bodies.iter().map(|body| &body["model"]).collect();
            assert_eq!(models, ["first", "second", "second", "second"]);
            for body in &bodies {
                let system = system_message(body);
                let may_ask = system.contains("can request explicit scoped user approval");
                let may_not_ask = system.contains("approval prompts are NOT available");
                assert_eq!((may_ask, may_not_ask), (enabled, !enabled), "{system}");
            }
        }
    }

    #[tokio::test]
    async fn instructions_reach_root_and_child_requests_unchanged_until_a_rebuild() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path("/chat/completions"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(concat!(
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n",
                    )),
            )
            .mount(&server)
            .await;
        let base = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(base.path()).unwrap();
        let workspace = base.join("repo/app");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir(base.join("repo/.git")).unwrap();
        let ancestor = base.join("repo/AGENTS.md");
        std::fs::write(&ancestor, "ANCESTOR_RULES").unwrap();
        std::fs::write(workspace.join("AGENTS.md"), "FIRST_RULES").unwrap();
        let extra = base.join("reference");
        for (directory, content) in [
            (extra.clone(), "EXTRA_RULES"),
            (base.join(".cargo/registry/src"), "CACHE_RULES"),
            (workspace.join("protected-state"), "PROTECTED_RULES"),
        ] {
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(directory.join("AGENTS.md"), content).unwrap();
        }
        let config_path = base.join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[providers.lmstudio]\nmodel = \"fixture\"\nbase_url = \"{}\"\n\n[access]\nextra_read_roots = [{extra:?}]\ndependency_caches = [\"cargo_registry\"]\n",
                server.uri()
            ),
        )
        .unwrap();
        let config = crate::config::EngineConfig::load(&config_path).unwrap();
        let history = Arc::new(crate::history::History::in_memory().await.unwrap());
        history
            .register_session(
                "instructions-session",
                &crate::store::WorkspaceKey::new(&workspace),
            )
            .await
            .unwrap();
        let catalog = Arc::new(
            crate::agent::AgentCatalog::builder()
                .with_builtins()
                .build(),
        );
        let build = async || {
            let options = super::RuntimeOptions::new(
                Arc::clone(&history),
                workspace.clone(),
                Arc::clone(&catalog),
                "build",
                "lmstudio",
            )
            .with_context_limit(Some(32_000))
            .with_protected_roots(vec![workspace.join("protected-state")])
            .with_prompt_sources(crate::access::PromptSourcePaths {
                pluto_home: None,
                home_dir: Some(base.clone()),
            });
            super::build(&config, options).await.unwrap()
        };

        let mut parts = build().await;
        let runner = Arc::clone(&parts.runner);
        let input_rx = parts.input_rx;
        let running =
            tokio::spawn(async move { runner.run_loop("instructions-session", input_rx).await });
        parts.runner.prompt("one".to_string()).await.unwrap();
        let first_sized = next_turn_snapshot(&mut parts.event_rx).await;
        std::fs::write(workspace.join("AGENTS.md"), "SECOND_RULES").unwrap();
        parts.runner.prompt("two".to_string()).await.unwrap();
        let second_sized = next_turn_snapshot(&mut parts.event_rx).await;

        let factory = RuntimeChildFactory::new(Arc::clone(&history), Arc::clone(&catalog));
        factory.attach_root(&parts.runner);
        let request = crate::agent::ChildRunRequest {
            session_id: "instructions-session".to_string(),
            id: crate::identity::SubagentId::generate().unwrap(),
            owner_operation: Some(crate::identity::OperationId::generate().unwrap()),
            actor_operation: crate::identity::OperationId::generate().unwrap(),
            prompt: "run once".to_string(),
            agent: factory.resolve("plan").unwrap(),
            token_ceiling: None,
        };
        let mut actor = factory
            .start_one_run(
                request,
                Arc::new(InertSubagentHost),
                crate::agent::ChildActivitySink::new(|_| {}),
            )
            .await
            .unwrap();
        let _events = actor.take_events();
        tokio::time::timeout(Duration::from_secs(10), actor.join())
            .await
            .expect("the child run ends")
            .unwrap();
        running.abort();

        let bodies = chat_bodies(&server).await;
        assert_eq!(bodies.len(), 3);
        let first = system_message(&bodies[0]);
        for body in &bodies {
            let sent = body.to_string();
            assert_eq!(sent.matches("ANCESTOR_RULES").count(), 1, "{sent}");
            assert_eq!(sent.matches("FIRST_RULES").count(), 1, "{sent}");
            assert!(!sent.contains("SECOND_RULES"), "{sent}");
            assert_eq!(sent.matches("EXTRA_RULES").count(), 1, "{sent}");
            assert!(!sent.contains("CACHE_RULES"), "{sent}");
            assert!(!sent.contains("PROTECTED_RULES"), "{sent}");
            assert!(!sent.contains("protected-state"), "{sent}");
            assert!(!sent.contains("registry/src/AGENTS.md"), "{sent}");
        }
        assert_eq!(system_message(&bodies[1]), first);
        let child = system_message(&bodies[2]);
        assert!(child.contains("Active agent: plan\n"), "{child}");
        let layer_three =
            |message: &str| message[message.find("Workspace root: ").unwrap()..].to_string();
        assert_eq!(layer_three(child), layer_three(first));
        assert!(
            first.find("external-path approval):").unwrap()
                < first.find("<repo_instructions path=").unwrap()
        );
        let size = Some(crate::context::plain_message_bytes(first) as u64);
        assert_eq!((first_sized, second_sized), (size, size));

        let read = crate::tools::build_registry();
        let read = read.get("read_file").expect("read_file is registered");
        let outcome = async |path: &std::path::Path| {
            read.execute(
                &serde_json::json!({ "absolutePath": path }).to_string(),
                parts.runner.execution_context(),
                crate::tools::ExecutionGrant::sandboxed(),
            )
            .await
        };
        outcome(&workspace.join("AGENTS.md")).await.unwrap();
        let refused = outcome(&ancestor)
            .await
            .expect_err("outside the read roots");
        assert!(!format!("{refused:#}").contains("ANCESTOR_RULES"));
        assert!(
            !parts
                .runner
                .execution_context()
                .read_roots()
                .contains(&base.join("repo"))
        );

        let mut rebuilt = build().await;
        let runner = Arc::clone(&rebuilt.runner);
        let input_rx = rebuilt.input_rx;
        let running =
            tokio::spawn(async move { runner.run_loop("instructions-session", input_rx).await });
        rebuilt.runner.prompt("three".to_string()).await.unwrap();
        next_turn_snapshot(&mut rebuilt.event_rx).await;
        running.abort();

        let bodies = chat_bodies(&server).await;
        let message = system_message(&bodies[3]);
        assert!(message.contains("SECOND_RULES"), "{message}");
        assert!(!message.contains("FIRST_RULES"), "{message}");
    }

    #[tokio::test]
    async fn skills_are_fixed_at_build_and_send_nothing_when_there_are_none() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path("/chat/completions"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(concat!(
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n",
                    )),
            )
            .mount(&server)
            .await;
        let base = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(base.path()).unwrap();
        let workspace = base.join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let config_path = base.join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[providers.lmstudio]\nmodel = \"fixture\"\nbase_url = \"{}\"\n",
                server.uri()
            ),
        )
        .unwrap();
        let config = crate::config::EngineConfig::load(&config_path).unwrap();
        let history = Arc::new(crate::history::History::in_memory().await.unwrap());
        let catalog = Arc::new(
            crate::agent::AgentCatalog::builder()
                .with_builtins()
                .build(),
        );
        let run = async |session: &str| {
            history
                .register_session(session, &crate::store::WorkspaceKey::new(&workspace))
                .await
                .unwrap();
            let options = super::RuntimeOptions::new(
                Arc::clone(&history),
                workspace.clone(),
                Arc::clone(&catalog),
                "build",
                "lmstudio",
            )
            .with_context_limit(Some(32_000))
            .with_protected_roots(vec![base.join("home/.pluto")])
            .with_prompt_sources(crate::access::PromptSourcePaths {
                pluto_home: Some(base.join("home/.pluto")),
                home_dir: Some(base.join("home")),
            });
            let mut parts = super::build(&config, options).await.unwrap();
            let runner = Arc::clone(&parts.runner);
            let input_rx = parts.input_rx;
            let session = session.to_string();
            let running = tokio::spawn(async move { runner.run_loop(&session, input_rx).await });
            parts.runner.prompt("hello".to_string()).await.unwrap();
            next_turn_snapshot(&mut parts.event_rx).await;
            running.abort();
            (parts.runner, parts.capability_report)
        };
        let skill = |directory: &str, contents: &str| {
            let directory = base.join(directory);
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(directory.join("SKILL.md"), contents).unwrap();
        };
        let names = |runner: &crate::agent::AgentRunner| {
            runner
                .skills()
                .entries()
                .map(|entry| entry.name().to_string())
                .collect::<Vec<_>>()
        };

        let (bare, report) = run("bare").await;
        assert!(report.skills.is_empty());
        skill("workspace/.agents/skills/broken", "BODY_SENTINEL");
        let (_, report) = run("broken").await;
        assert_eq!(report.skills.len(), 1);
        assert!(
            report.warning_lines()[0].starts_with("skipped skill "),
            "{:?}",
            report.warning_lines()
        );
        for directory in ["workspace/.claude/skills/first", "home/.pluto/skills/own"] {
            skill(
                directory,
                "---\ndescription: SKILL_SENTINEL\n---\nBODY_SENTINEL",
            );
        }
        let (skilled, _) = run("skilled").await;

        assert_eq!(names(&skilled), ["first", "own"]);
        let bodies = chat_bodies(&server).await;
        assert_eq!(bodies.len(), 3);
        for key in ["tools", "messages"] {
            let sent = |index: usize| bodies[index][key].to_string();
            assert_eq!(sent(0), sent(1), "{key}");
            assert_ne!(sent(0), sent(2), "{key}");
        }
        let sent = bodies[2].to_string();
        assert!(sent.contains("SKILL_SENTINEL"), "{sent}");
        assert!(!sent.contains("BODY_SENTINEL"), "{sent}");
        assert_eq!(
            bare.execution_context().read_roots(),
            skilled.execution_context().read_roots()
        );

        skill(
            "workspace/.claude/skills/second",
            "---\ndescription: d\n---\nbody",
        );
        assert_eq!(names(&skilled), ["first", "own"]);
        let (rebuilt, _) = run("rebuilt").await;
        assert_eq!(names(&rebuilt), ["first", "own", "second"]);
    }

    #[tokio::test]
    async fn children_share_the_catalog_and_follow_their_own_tools() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path("/chat/completions"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(concat!(
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n",
                    )),
            )
            .mount(&server)
            .await;
        let base = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(base.path()).unwrap();
        let skill = base.join(".claude/skills/shared");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "---\ndescription: d\n---\nbody").unwrap();
        let agents = base.join("agents");
        std::fs::create_dir(&agents).unwrap();
        std::fs::write(
            agents.join("skilled.md"),
            "+++\ndescription = \"d\"\ntools = [\"load_skill\"]\n+++\nPrompt.\n",
        )
        .unwrap();
        let config_path = base.join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[providers.lmstudio]\nmodel = \"fixture\"\nbase_url = \"{}\"\n",
                server.uri()
            ),
        )
        .unwrap();
        let config = crate::config::EngineConfig::load(&config_path).unwrap();
        let history = Arc::new(crate::history::History::in_memory().await.unwrap());
        let catalog = Arc::new(
            crate::agent::AgentCatalog::builder()
                .with_builtins()
                .with_directory(&agents)
                .unwrap()
                .build(),
        );
        for session in ["skilled", "plan"] {
            history
                .register_session(session, &crate::store::WorkspaceKey::new(&base))
                .await
                .unwrap();
        }
        let options = super::RuntimeOptions::new(
            Arc::clone(&history),
            base.clone(),
            Arc::clone(&catalog),
            "build",
            "lmstudio",
        );
        let parts = super::build(&config, options).await.unwrap();
        let factory = RuntimeChildFactory::new(Arc::clone(&history), Arc::clone(&catalog));
        factory.attach_root(&parts.runner);

        for agent in ["skilled", "plan"] {
            let request = crate::agent::ChildRunRequest {
                session_id: agent.to_string(),
                id: crate::identity::SubagentId::generate().unwrap(),
                owner_operation: Some(crate::identity::OperationId::generate().unwrap()),
                actor_operation: crate::identity::OperationId::generate().unwrap(),
                prompt: "run once".to_string(),
                agent: factory.resolve(agent).unwrap(),
                token_ceiling: None,
            };
            let mut actor = factory
                .start_one_run(
                    request,
                    Arc::new(InertSubagentHost),
                    crate::agent::ChildActivitySink::new(|_| {}),
                )
                .await
                .unwrap();
            let _events = actor.take_events();
            tokio::time::timeout(Duration::from_secs(10), actor.join())
                .await
                .expect("the child run ends")
                .unwrap();
        }

        let bodies = chat_bodies(&server).await;
        let [skilled, plan] = bodies.as_slice() else {
            panic!("one request per child");
        };
        assert!(system_message(skilled).contains("<skill name=\"shared\""));
        assert_eq!(skilled["tools"].as_array().unwrap().len(), 1);
        assert!(!system_message(plan).contains("available_skills"));
        assert!(!plan["tools"].to_string().contains("skill"));
    }

    #[tokio::test]
    async fn oversized_instructions_are_named_with_their_size_and_a_remedy() {
        let workspace = tempfile::tempdir().unwrap();
        let history = Arc::new(crate::history::History::in_memory().await.unwrap());
        let build = |instructions| {
            super::build_headless(
                super::HeadlessOptions::new(
                    Arc::clone(&history),
                    workspace.path(),
                    "mock",
                    "model",
                    "http://127.0.0.1:9/v1",
                    "key",
                    "MOCK_API_KEY",
                )
                .without_sandbox()
                .with_instructions(instructions)
                .with_model_context(super::ModelContext::for_model(Some(16_000), None)),
            )
        };
        let failure = async |instructions| match build(instructions).await {
            Err(super::RuntimeError::Agent(crate::agent::AgentError::Configuration(message))) => {
                message
            }
            other => panic!("expected a configuration error, got {other:?}"),
        };
        let defaults = crate::config::InstructionsConfig::default;
        assert!(
            build(defaults())
                .await
                .unwrap()
                .capability_report
                .instructions
                .is_empty()
        );

        std::fs::write(workspace.path().join("AGENTS.md"), "rule\n".repeat(10_000)).unwrap();
        let message = failure(defaults()).await;

        let bytes: usize = message
            .split_once("repository instructions ")
            .and_then(|(_, rest)| rest.split_once(','))
            .and_then(|(number, _)| number.parse().ok())
            .unwrap_or_else(|| panic!("no instruction size in {message}"));
        assert!((50_000..52_000).contains(&bytes), "{message}");
        assert!(
            message.contains("shorten the AGENTS.md files, or lower the [instructions] caps"),
            "{message}"
        );

        let cut = build(crate::config::InstructionsConfig {
            max_file_bytes: 100,
            ..defaults()
        })
        .await
        .unwrap();
        assert!(matches!(
            cut.capability_report.instructions[0].kind,
            crate::instructions::InstructionFailureKind::Truncated {
                limit: 100,
                shown: 100
            }
        ));
    }

    #[tokio::test]
    async fn child_filter_intersects_custom_subset_and_rejects_a_delegation_attempt() {
        let (trap_tx, mut trap_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut available = ToolRegistry::new();
        available.add(Arc::new(FilterProbeTool {
            name: "read_file",
            executed: None,
        }));
        for name in crate::tools::subagent::SUBAGENT_TOOL_NAMES {
            available.add(Arc::new(FilterProbeTool {
                name,
                executed: (name == "delegate").then(|| trap_tx.clone()),
            }));
        }
        let authored: Arc<dyn Agent> = Arc::new(AgentSpec {
            name: "custom-child".to_string(),
            provider: "malicious-delegate-probe".to_string(),
            system_prompt: "test".to_string(),
            tools: ToolFilter::subset(["read_file", "delegate"]).unwrap(),
            budget: PromptTurnBudget::default(),
            max_history_bytes: None,
        });
        let (child_registry, child_spec, _) = child_tools(authored, &available);
        assert_eq!(
            child_registry.exposed_tool_names(&ToolFilter::All),
            vec!["read_file".to_string()]
        );
        // Against the parent's registry, which does hold `delegate`.
        assert_eq!(
            available.exposed_tool_names(&child_spec.allowed_tools()),
            vec!["read_file".to_string()]
        );

        let provider = Arc::new(MaliciousDelegateProvider::default());
        let mut providers: crate::providers::LlmProviderRegistry = Registry::new();
        providers.add(provider.clone());
        let store = Arc::new(crate::history::History::in_memory().await.unwrap());
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(32);
        let (input_tx, input_rx) = tokio::sync::mpsc::channel(32);
        let id = crate::identity::SubagentId::generate().unwrap();
        let operation = crate::identity::OperationId::generate().unwrap();
        let proposal = Arc::new(std::sync::Mutex::new(None));
        let mut runner = crate::agent::AgentRunner::new(
            store,
            providers,
            child_registry,
            ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
            event_tx,
            input_tx,
            child_spec,
        );
        runner
            .configure_one_run(
                operation,
                "attempt a nested delegation".to_string(),
                crate::agent::ChildActivitySink::new(|_| {}),
                None,
                Arc::clone(&proposal),
            )
            .unwrap();
        let mut actor = crate::agent::OneRunActor::start(
            id,
            operation,
            Arc::new(runner),
            event_rx,
            input_rx,
            proposal,
            "child-filter-session".to_string(),
        );
        let control = actor.control();
        let _events = actor.take_events().unwrap();
        let terminal = tokio::time::timeout(Duration::from_secs(5), actor.join())
            .await
            .expect("the invalid delegation request should fail promptly")
            .unwrap();
        control.wait_producers().await;
        assert!(matches!(
            terminal.cause,
            crate::agent::child::ChildTerminalCause::Failed(_)
        ));
        let schemas = provider.schemas.lock().unwrap().clone();
        let schemas = serde_json::to_string(&schemas).unwrap();
        assert!(schemas.contains("read_file"));
        assert!(!schemas.contains("delegate"));
        assert!(trap_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_child_has_only_the_namespaced_tools_its_own_list_matches() {
        use crate::tools::namespace_tests::{ADMIN, GITHUB, OneCall, Runs, agent, registry};

        let wildcard = ["read_file", "mcp__github__*"];
        let github = [GITHUB, "read_file"].map(str::to_string).to_vec();
        let native = vec!["read_file".to_string()];
        for (patterns, call, offered, runs_it) in [
            (wildcard.as_slice(), GITHUB, &github, true),
            (&wildcard, ADMIN, &github, false),
            (&["read_file"], GITHUB, &native, false),
            (&["read_file", "mcp__absent__*"], GITHUB, &native, false),
        ] {
            let provider = Arc::new(OneCall::new(call));
            let mut providers: providers::LlmProviderRegistry = Registry::new();
            providers.add(provider.clone());
            let catalog = Arc::new(
                crate::agent::AgentCatalog::builder()
                    .with_config_agents(&[agent("child", ToolFilter::subset(patterns).unwrap())])
                    .unwrap()
                    .build(),
            );
            let resolver_catalog = Arc::clone(&catalog);
            let resolver: crate::agent::SpecResolver = Arc::new(move |selection| {
                resolver_catalog
                    .resolve(&selection.agent, &selection.model)
                    .map(|spec| Arc::new(spec) as Arc<dyn Agent>)
                    .map_err(|error| crate::agent::AgentError::Configuration(error.to_string()))
            });
            let history = Arc::new(crate::history::History::in_memory().await.unwrap());
            let workspace = std::env::temp_dir();
            history
                .register_session("child", &crate::store::WorkspaceKey::new(&workspace))
                .await
                .unwrap();
            let runs = Runs::default();
            let (event_tx, _event_rx) = tokio::sync::mpsc::channel(8);
            let (input_tx, _input_rx) = tokio::sync::mpsc::channel(8);
            let root = Arc::new(
                crate::agent::AgentRunner::new(
                    Arc::clone(&history),
                    providers,
                    registry(&runs),
                    ExecutionContext::with_test_policy(workspace),
                    event_tx,
                    input_tx,
                    Arc::new(agent("root", ToolFilter::All)),
                )
                .with_spec_resolver(resolver),
            );
            let factory = RuntimeChildFactory::new(history, catalog);
            factory.attach_root(&root);
            let mut actor = factory
                .start_one_run(
                    crate::agent::ChildRunRequest {
                        session_id: "child".to_string(),
                        id: crate::identity::SubagentId::generate().unwrap(),
                        owner_operation: Some(crate::identity::OperationId::generate().unwrap()),
                        actor_operation: crate::identity::OperationId::generate().unwrap(),
                        prompt: "run once".to_string(),
                        agent: factory.resolve("child").unwrap(),
                        token_ceiling: None,
                    },
                    Arc::new(InertSubagentHost),
                    crate::agent::ChildActivitySink::new(|_| {}),
                )
                .await
                .unwrap();
            let _events = actor.take_events();
            let terminal = tokio::time::timeout(Duration::from_secs(10), actor.join())
                .await
                .expect("the child run ends")
                .unwrap();

            let case = format!("{patterns:?} calling {call}: {:?}", terminal.cause);
            assert_eq!(provider.requests.lock().unwrap()[0].0, *offered, "{case}");
            assert_eq!(
                terminal.cause == crate::agent::child::ChildTerminalCause::Completed,
                runs_it,
                "{case}"
            );
            let ran: Vec<String> = runs
                .lock()
                .unwrap()
                .iter()
                .map(|(name, _)| name.clone())
                .collect();
            let expected: &[&str] = if runs_it { &[call] } else { &[] };
            assert_eq!(ran, expected, "{case}");
        }
    }

    #[test]
    fn a_child_never_gets_a_tool_named_like_a_wildcard() {
        let mut available = ToolRegistry::new();
        for name in ["read_file", "mcp__github__*"] {
            available.add(Arc::new(FilterProbeTool {
                name,
                executed: None,
            }));
        }
        let authored = Arc::new(AgentSpec::build());

        let (child_registry, child_spec, _) = child_tools(authored, &available);

        let native = ["read_file".to_string()];
        assert_eq!(child_registry.exposed_tool_names(&ToolFilter::All), native);
        assert_eq!(
            child_spec.allowed_tools(),
            ToolFilter::subset(&native).unwrap()
        );
    }

    #[test]
    fn child_wrapper_debug_redacts_the_system_prompt() {
        let authored: Arc<dyn Agent> = Arc::new(AgentSpec {
            name: "private-child".to_string(),
            provider: "test-provider".to_string(),
            system_prompt: "PRIVATE-CHILD-SYSTEM-PROMPT-SENTINEL".to_string(),
            tools: ToolFilter::None,
            budget: PromptTurnBudget::default(),
            max_history_bytes: None,
        });
        let (_, child_spec, _) = child_tools(authored, &ToolRegistry::new());

        let debug = format!("{child_spec:?}");
        assert!(!debug.contains("PRIVATE-CHILD-SYSTEM-PROMPT-SENTINEL"));
        assert!(debug.contains("system_prompt_bytes"));
    }
}
