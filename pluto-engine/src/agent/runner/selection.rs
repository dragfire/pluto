use std::sync::Arc;

use super::AgentRunner;
use super::grants::SharedApprovalGrants;
use crate::agent::protocol::{AgentCapabilitySnapshot, AgentEvent, AgentInput, AgentTransition};
use crate::agent::spec::Agent;
use crate::agent::{AgentError, Result};
use crate::config::RetryConfig;
use crate::config::{CompactionMode, ReasoningEffort};
use crate::providers::{LlmProvider, LlmProviderRegistry, LlmRequestOptions};
use crate::tools::ApprovalPolicy;
use crate::tools::{FilteredToolView, ToolRegistry};

pub(super) fn snapshot_of(agent: &str, view: &FilteredToolView<'_>) -> AgentCapabilitySnapshot {
    AgentCapabilitySnapshot::new(agent, view.exposed_names().map(str::to_string).collect())
}

/// The live behavior identity: which agent definition, running on which model.
///
/// One type rather than two fields so the pair cannot drift. Resolving an agent
/// needs the model (an agent that pinned no provider inherits the active one)
/// and resolving a model needs the agent (the prompt and tool filter come from
/// it), so a swap of either is a re-resolve of both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSelection {
    pub agent: String,
    pub model: String,
}

impl AgentSelection {
    pub fn new(agent: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            agent: agent.into(),
            model: model.into(),
        }
    }
}
/// Re-derives an `Arc<dyn Agent>` for a complete selection, enabling live agent
/// and model switching. The CLI builds it from its agent catalog and model
/// catalog; engine tests leave it unset to disable switching.
pub type SpecResolver = Arc<dyn Fn(&AgentSelection) -> Result<Arc<dyn Agent>> + Send + Sync>;

/// What the runner is currently running, held together under one lock so a
/// reader can never observe an agent paired with the model it was not resolved
/// against.
#[derive(Debug)]
pub(super) struct Active {
    pub(super) selection: AgentSelection,
    pub(super) spec: Arc<dyn Agent>,
    // Catalog publication must not change the active transport or its limits.
    pub(super) provider: Option<Arc<dyn LlmProvider>>,
}

/// Registry and resolver share a generation. Readers retain the snapshot while
/// resolving, without holding a lock across an application-supplied callback.
#[derive(Clone)]
pub(super) struct ProviderSnapshot {
    pub(super) registry: LlmProviderRegistry,
    pub(super) resolver: Option<SpecResolver>,
}

impl AgentRunner {
    /// Publish one registry/resolver generation. In-flight resolutions retain
    /// their snapshot, and live requests retain their provider `Arc`.
    /// The frontend selects the active model through the ordinary switch path.
    ///
    /// `credential_environment` is the exclusion list the *new* registry
    /// implies, and it is applied before the registry is swapped in. Publishing
    /// the two separately leaves a provider added mid-session authenticating with
    /// a variable that a tool policy computed at launch still lets `bash` read.
    pub fn reload_providers(
        &self,
        providers: LlmProviderRegistry,
        resolver: SpecResolver,
        credential_environment: Vec<String>,
    ) {
        self.execution_context
            .policy()
            .exclude_environment(credential_environment);
        *self
            .providers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(ProviderSnapshot {
            registry: providers,
            resolver: Some(resolver),
        });
        tracing::info!("provider registry reloaded");
    }

    /// The registry, under a read lock. Cloned `Arc`s outlive the guard, so a
    /// live request is never holding the lock while it streams.
    pub(super) fn provider_for(&self, id: &str) -> Option<Arc<dyn LlmProvider>> {
        let active = self
            .active
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if active.spec.provider_id() == id {
            return active.provider.clone();
        }
        self.providers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .registry
            .get(id)
    }

    /// Read the current agent spec. Cheap: clones the `Arc` under a read lock.
    pub(super) fn spec(&self) -> Arc<dyn Agent> {
        self.active
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .spec
            .clone()
    }

    pub(super) fn recall_result_available(&self) -> bool {
        let spec = self.spec();
        FilteredToolView::new(&self.tools, &spec.allowed_tools())
            .contains(crate::tools::recall_result::RECALL_RESULT_TOOL_NAME)
    }

    /// The provider and model a request is going to, for log fields: the
    /// adapter's own name (`openrouter`, or `openai-compatible` for a custom
    /// endpoint) and the selected model id.
    pub(super) fn request_identity(&self) -> (String, String) {
        let spec = self.spec();
        let provider = self.provider_for(spec.provider_id()).map_or_else(
            || spec.provider_id().to_string(),
            |provider| provider.name().to_string(),
        );
        (provider, self.selection().model)
    }

    /// The live agent/model pair.
    pub fn selection(&self) -> AgentSelection {
        self.active
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .selection
            .clone()
    }

    /// Resolve a selection without applying it, rejecting one whose requests
    /// could not fit its model window unless the active one is oversized too.
    ///
    /// Separate from [`apply`] so a caller can reject a bad target at the moment
    /// the user asks, rather than at some later boundary where the error has no
    /// obvious cause.
    pub(super) fn resolve(&self, selection: &AgentSelection) -> Result<Active> {
        let snapshot = self
            .providers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let active = self.resolve_with_snapshot(selection, &snapshot)?;
        self.check_switch(active.spec.as_ref())?;
        Ok(active)
    }

    /// Hot-swap the live selection, taking effect on the next LLM call.
    ///
    /// The single write path for the active spec: `set_model` and `set_agent`
    /// both funnel here so validation, logging, and the paired update of
    /// selection and spec cannot diverge between the two.
    async fn apply(&self, selection: AgentSelection) -> Result<()> {
        let active = self.resolve(&selection)?;
        tracing::info!(
            agent = %selection.agent,
            model = %selection.model,
            "switched active selection"
        );
        *self
            .active
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = active;
        Ok(())
    }

    pub(super) fn capability_snapshot(&self, spec: &dyn Agent) -> AgentCapabilitySnapshot {
        snapshot_of(
            spec.name(),
            &FilteredToolView::new(&self.tools, &spec.allowed_tools()),
        )
    }

    /// Persist the transition before publishing the new active behavior. A
    /// failed write therefore leaves both runtime state and durable history on
    /// the old agent.
    pub(super) async fn apply_agent_for_session(
        &self,
        session_id: &str,
        selection: AgentSelection,
    ) -> Result<()> {
        let target = self.resolve(&selection)?;
        let before = {
            let active = self
                .active
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.capability_snapshot(active.spec.as_ref())
        };
        let after = self.capability_snapshot(target.spec.as_ref());
        if before.agent != after.agent {
            self.history_store
                .save_agent_transition(session_id, AgentTransition::new(before, after))
                .await?;
        }
        *self
            .active
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = target;
        Ok(())
    }

    /// Hot-swap the live model, keeping the current agent.
    pub async fn set_model(&self, id: &str) -> Result<()> {
        let mut selection = self.selection();
        selection.model = id.to_string();
        self.apply(selection).await
    }

    /// Hot-swap the live agent, keeping the current model.
    ///
    /// Direct application, so it is only correct between turns. Frontends
    /// driving a live `run_loop` should use [`request_agent_switch`], which
    /// defers to the turn boundary; this is the path for the mock drivers and
    /// headless clients that own their own loop.
    pub async fn set_agent(&self, name: &str) -> Result<()> {
        let mut selection = self.selection();
        selection.agent = name.to_string();
        self.apply(selection).await
    }

    /// Change the reasoning level used for subsequent provider requests.
    /// `None` disables optional thinking; models marked always-thinking should
    /// be passed their configured default by the caller instead.
    pub fn set_reasoning_effort(&self, effort: Option<ReasoningEffort>) {
        *self
            .reasoning_effort
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = effort;
    }

    pub fn compaction_mode(&self) -> CompactionMode {
        *self
            .compaction_mode
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn set_compaction_mode(&self, mode: CompactionMode) {
        *self
            .compaction_mode
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = mode;
    }

    /// Change host-approval resolution for subsequent tool calls. Existing
    /// calls keep the grant decision made when their LLM response arrived;
    /// changing the policy never rewrites an approval request already shown to
    /// the user.
    pub fn set_approval_policy(&self, policy: ApprovalPolicy) {
        self.execution_context.policy().set_approval(policy);
    }

    pub(super) fn request_options(&self, conversation_id: &str) -> LlmRequestOptions {
        LlmRequestOptions {
            reasoning_effort: *self
                .reasoning_effort
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            // A turn's completion is deliberately unbounded; see
            // `LlmRequestOptions::max_output_tokens`.
            max_output_tokens: None,
            conversation_id: Some(conversation_id.to_string()),
        }
    }

    /// Validate and apply a requested model switch, then announce the result
    /// through the agent event channel. A validation failure is an ordinary
    /// rejection for frontends; only failure to announce the result is
    /// returned to the caller.
    pub async fn request_model_switch(&self, id: &str) -> Result<()> {
        self.request_model_switch_with_options(id, None).await
    }

    pub async fn request_model_switch_with_options(
        &self,
        id: &str,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> Result<()> {
        let result = self.set_model(id).await;
        if result.is_ok() {
            self.set_reasoning_effort(reasoning_effort);
        }
        let event = match result {
            Ok(()) => AgentEvent::ModelSwitchAccepted {
                id: id.to_string(),
                reasoning_effort,
                context_tokens: self.spec().automatic_budget_inputs().0,
            },
            Err(error) => AgentEvent::ModelSwitchRejected {
                id: id.to_string(),
                reason: error.to_string(),
            },
        };
        self.emit(event).await
    }

    /// Ask the actor loop to switch the active agent.
    ///
    /// Goes through the input channel rather than calling [`set_agent`] because
    /// only `run_loop` knows whether a turn is in flight. A switch applied mid
    /// turn would change the tool allowlist and system prompt underneath tool
    /// calls the model issued under the old ones, so the loop defers it to the
    /// next `Idle` and reports `AgentSwitchQueued` in the meantime.
    ///
    /// Clients without a live `run_loop` (the mock drivers, headless) must call
    /// [`set_agent`] instead — nothing would ever drain the request here.
    pub async fn request_agent_switch(&self, agent: &str) -> Result<()> {
        self.input_tx
            .send(AgentInput::AgentSwitchRequested {
                agent: agent.to_string(),
            })
            .await?;
        Ok(())
    }
}

/// One coherent view of the root runtime used while constructing a child.
/// The selected spec and its provider registry come from the same publication
/// generation, while mutable per-run services are copied after resolution.
#[derive(Debug, Clone)]
pub(crate) struct ChildRuntimeSnapshot {
    pub(crate) spec: Arc<dyn Agent>,
    pub(crate) selection: AgentSelection,
    pub(crate) providers: LlmProviderRegistry,
    pub(crate) reasoning_effort: Option<ReasoningEffort>,
    pub(crate) compaction_mode: CompactionMode,
    pub(crate) tools: ToolRegistry,
    pub(crate) grants: SharedApprovalGrants,
    pub(crate) retry: RetryConfig,
}

impl AgentRunner {
    pub(super) fn resolve_with_snapshot(
        &self,
        selection: &AgentSelection,
        snapshot: &ProviderSnapshot,
    ) -> Result<Active> {
        let resolver = snapshot.resolver.as_ref().ok_or(AgentError::Configuration(
            "agent switching disabled".to_string(),
        ))?;
        let spec = resolver(selection)?;
        let provider = snapshot.registry.get(spec.provider_id()).ok_or_else(|| {
            AgentError::Configuration(format!(
                "unknown provider for model '{}': {}",
                selection.model,
                spec.provider_id()
            ))
        })?;
        Ok(Active {
            selection: selection.clone(),
            spec,
            provider: Some(provider),
        })
    }
}
