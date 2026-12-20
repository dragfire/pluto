//! Provider snapshot publication, resolution, and the live selection.
//!
//! One immutable registry/resolver generation is published under one lock, and
//! a resolution retains the snapshot across the application-supplied callback so
//! a callback cannot observe mixed generations.

use super::*;

/// What the runner is currently running, held together under one lock so a
/// reader can never observe an agent paired with the model it was not resolved
/// against.
#[derive(Debug)]
pub(super) struct Active {
    pub(super) selection: AgentSelection,
    pub(super) spec: Arc<dyn Agent>,
    // Catalog publication must not change the active transport or its limits.
    pub(super) provider: Option<Arc<dyn crate::providers::LlmProvider>>,
}

/// Registry and resolver share a generation. Readers retain the snapshot while
/// resolving, without holding a lock across an application-supplied callback.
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
    pub(super) fn provider_for(&self, id: &str) -> Option<Arc<dyn crate::providers::LlmProvider>> {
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

    /// Resolve a selection without applying it.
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

    /// Hot-swap the live selection, taking effect on the next LLM call.
    ///
    /// The single write path for the active spec: `set_model` and `set_agent`
    /// both funnel here so validation, logging, and the paired update of
    /// selection and spec cannot diverge between the two.
    pub(super) async fn apply(&self, selection: AgentSelection) -> Result<()> {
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
}
