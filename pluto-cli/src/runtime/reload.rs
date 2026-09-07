//! Rebuilding the provider registry of a running session.
//!
//! `/provider add` writes `credentials.toml`, the `[providers.*]` section and
//! the synced model cache, and then used to end with "restart pluto to use
//! it": the registry is built once at launch, so the provider the user had
//! just configured was unusable until the process was restarted. On a fresh
//! install that made quitting the first thing a new user had to do.
//!
//! Everything needed to rebuild is already on disk by the time the flow
//! finishes, so this re-reads it and hands the result to
//! `AgentRunner::reload_providers`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use pluto_engine::agent::{AgentCatalog, AgentRunner};
use pluto_engine::config::{EngineConfig, ModelDescriptor};
use pluto_engine::providers::ProviderFailure;
use pluto_engine::runtime;

/// The three files a reload re-reads. Injected rather than resolved here so
/// the reload can be exercised against a temporary home — resolving them from
/// the environment would make every test of this path mutate process-global
/// state that its neighbours read.
#[derive(Debug, Clone)]
pub(super) struct ReloadPaths {
    pub(super) config: PathBuf,
    pub(super) models: PathBuf,
    pub(super) credentials: PathBuf,
}

/// A fully built runtime generation that has not been published yet.
///
/// Keeping the registry and resolver together until the host has also built
/// its command registry lets a refresh fail before any live state is swapped.
pub(super) struct PreparedReload {
    pub(super) models: BTreeMap<String, ModelDescriptor>,
    pub(super) failures: Vec<ProviderFailure>,
    pub(super) has_providers: bool,
    runtime: runtime::ProviderReload,
}

/// The session-scoped inputs a reload needs that are not re-read from disk.
///
/// Held rather than re-derived: the agent catalog is assembled from built-ins,
/// config and `~/.pluto/agents` at startup, and the context budget is resolved
/// against the same `[ui] context_limit`. Re-deriving either here would let a
/// reload silently disagree with the session it is reloading.
#[derive(Clone)]
pub(super) struct ProviderReloader {
    catalog: Arc<AgentCatalog>,
    /// The `[ui] context_limit` a person set, if any. Passed through so a
    /// reload sizes history the way startup did: a provider added mid-session
    /// must not silently get a different budget than a restart would give it.
    context_limit: Option<u32>,
    context_tokens: u32,
    paths: ReloadPaths,
}

impl std::fmt::Debug for ProviderReloader {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProviderReloader")
            .field("context_limit", &self.context_limit)
            .field("context_tokens", &self.context_tokens)
            .field("paths", &self.paths)
            .finish_non_exhaustive()
    }
}

impl ProviderReloader {
    pub(super) fn new(
        catalog: Arc<AgentCatalog>,
        context_limit: Option<u32>,
        context_tokens: u32,
        paths: ReloadPaths,
    ) -> Self {
        Self {
            catalog,
            context_limit,
            context_tokens,
            paths,
        }
    }

    /// Prepare provider setup from the latest local catalog before the host
    /// validates its command registry and publishes either generation.
    pub(super) async fn prepare(&self) -> Result<PreparedReload> {
        let cache = pluto_engine::models::load(&self.paths.models);
        self.prepare_catalog(&cache).await
    }

    /// Build a runtime generation from an already merged catalog. Network
    /// discovery happens before this method; this step only reads local state
    /// and constructs providers and their resolver.
    pub(super) async fn prepare_catalog(
        &self,
        cache: &pluto_engine::models::ModelsFile,
    ) -> Result<PreparedReload> {
        let config = EngineConfig::load(&self.paths.config)
            .with_context(|| format!("re-reading {}", self.paths.config.display()))?;
        let models = config.model_descriptors_with(cache);
        let credentials = pluto_engine::credentials::load(&self.paths.credentials);

        let reload = runtime::reload_providers(
            &config,
            Arc::clone(&self.catalog),
            models.clone(),
            &credentials,
            self.context_limit,
            self.context_tokens,
        )
        .await;
        let has_providers = !reload.registry.is_empty();
        let failures = reload.failures.clone();
        Ok(PreparedReload {
            models,
            failures,
            has_providers,
            runtime: reload,
        })
    }

    /// Publish a prepared generation after all host-side validation has
    /// succeeded.
    pub(super) fn publish(&self, runner: &Arc<AgentRunner>, prepared: PreparedReload) {
        runner.reload_providers(
            prepared.runtime.registry,
            prepared.runtime.resolver,
            prepared.runtime.credential_environment,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;
    use pluto_engine::agent::{Agent, AgentSpec, PromptTurnBudget, ToolFilter};
    use pluto_engine::history::History;
    use pluto_engine::registry::Registry;
    use pluto_engine::tools::ExecutionContext;

    /// A runner in the state a first run leaves behind: no providers, and a
    /// resolver that can name a model nothing can dial yet.
    async fn unconfigured_runner() -> Arc<AgentRunner> {
        let store = Arc::new(History::in_memory().await.expect("in-memory history"));
        let (event_tx, _event_rx) = mpsc::channel(16);
        let (input_tx, _input_rx) = mpsc::channel(16);
        let spec = |provider: &str| -> Arc<dyn Agent> {
            Arc::new(AgentSpec {
                name: "build".to_string(),
                provider: provider.to_string(),
                system_prompt: "test".to_string(),
                tools: ToolFilter::All,
                budget: PromptTurnBudget::default(),
                max_history_bytes: None,
            })
        };
        Arc::new(
            AgentRunner::new(
                store,
                Registry::new(),
                Registry::new(),
                ExecutionContext::with_test_policy(std::env::current_dir().expect("cwd")),
                event_tx,
                input_tx,
                spec(""),
            )
            .with_spec_resolver(Arc::new(move |selection| Ok(spec(&selection.model)))),
        )
    }

    /// The whole point of the reload: a provider written to the config while
    /// the session is running becomes selectable in that session. Before this,
    /// the registry was built once at launch and the flow ended by telling the
    /// user to restart — on a fresh install, that meant quitting was the first
    /// thing they did.
    #[tokio::test]
    async fn a_provider_written_mid_session_becomes_selectable_without_a_restart() {
        let home = tempfile::tempdir().expect("tempdir");
        let paths = ReloadPaths {
            config: home.path().join("config.toml"),
            models: home.path().join("models.toml"),
            credentials: home.path().join("credentials.toml"),
        };
        // lmstudio, because a local server authenticates with anything: the
        // reload is exercised without a credential the test would have to fake.
        std::fs::write(
            &paths.config,
            "[agent]\nactive = \"build\"\nactive_provider = \"\"\n\n\
             [providers.lmstudio]\nmodel = \"local-small\"\n",
        )
        .expect("write config");

        let runner = unconfigured_runner().await;
        runner
            .set_model("lmstudio")
            .await
            .expect_err("nothing is registered before the reload");

        let reloader = ProviderReloader::new(
            Arc::new(
                pluto_engine::agent::AgentCatalog::builder()
                    .with_builtins()
                    .build(),
            ),
            None,
            200_000,
            paths,
        );
        let outcome = reloader.prepare().await.expect("prepare");

        assert!(outcome.has_providers);
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
        assert!(
            outcome.models.contains_key("lmstudio"),
            "the bare model must reach the picker: {:?}",
            outcome.models.keys().collect::<Vec<_>>()
        );
        reloader.publish(&runner, outcome);
        runner
            .set_model("lmstudio")
            .await
            .expect("selectable after the reload");
    }

    /// A reload that still cannot build anything reports it rather than
    /// claiming success — the session stays in onboarding instead of accepting
    /// a prompt it cannot answer.
    #[tokio::test]
    async fn a_reload_that_builds_nothing_says_so() {
        let home = tempfile::tempdir().expect("tempdir");
        let paths = ReloadPaths {
            config: home.path().join("config.toml"),
            models: home.path().join("models.toml"),
            credentials: home.path().join("credentials.toml"),
        };
        std::fs::write(
            &paths.config,
            "[agent]\nactive = \"build\"\nactive_provider = \"\"\n\n\
             [providers.broken]\nmodel = \"m\"\napi_key = \"k\"\n",
        )
        .expect("write config");

        let runner = unconfigured_runner().await;
        let reloader = ProviderReloader::new(
            Arc::new(
                pluto_engine::agent::AgentCatalog::builder()
                    .with_builtins()
                    .build(),
            ),
            None,
            200_000,
            paths,
        );
        let outcome = reloader.prepare().await.expect("prepare");

        assert!(!outcome.has_providers);
        let failure = outcome.failures.first().expect("the reason is kept");
        assert_eq!(failure.name, "broken");
        assert!(failure.reason.contains("missing base_url"), "{failure:?}");
        reloader.publish(&runner, outcome);
    }
}
