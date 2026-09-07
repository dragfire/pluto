//! Shared model-catalog refresh orchestration.
//!
//! Network work is owned here so the CLI, provider setup, and TUI use the same
//! source selection, timeout, merge, retry, metadata, and failure semantics.
//! Hosts decide where the cache lives and when a report is published.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::{StreamExt, stream};
use tokio::sync::{Mutex, Semaphore, watch};

use super::{
    ConfiguredSource, DiscoveryResult, MetadataAdapter, MetadataProvider, ModelSourceError,
    ModelsFile, ProviderId, SourceFailure, SyncSummary, apply_discovery, configured_sources,
};
use crate::config::EngineConfig;
use crate::credentials::Credentials;

pub const HOSTED_STALE_AFTER: Duration = Duration::from_secs(24 * 60 * 60);
pub const LM_STUDIO_STALE_AFTER: Duration = Duration::from_secs(60);
pub const AUTOMATIC_RETRY_COOLDOWN: Duration = Duration::from_secs(5 * 60);
pub const PROVIDER_DEADLINE: Duration = Duration::from_secs(15);
pub const METADATA_DEADLINE: Duration = Duration::from_secs(10);
pub const MAX_CONCURRENT_PROVIDERS: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshScope {
    All,
    Provider(ProviderId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshReason {
    Startup,
    PickerOpen,
    PickerAction,
    Command,
    ProviderSetup,
}

impl RefreshReason {
    pub fn is_explicit(self) -> bool {
        matches!(
            self,
            Self::PickerAction | Self::Command | Self::ProviderSetup
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderFailureKind {
    Configuration,
    Unsupported,
    Provider,
    Superseded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderRefreshStatus {
    Updated(SyncSummary),
    SkippedFresh,
    SkippedDisabled,
    RetryCoolingDown,
    Failed {
        kind: ProviderFailureKind,
        reason: String,
        cached_models: usize,
    },
    Superseded {
        cached_models: usize,
    },
}

impl ProviderRefreshStatus {
    pub fn failed(&self) -> bool {
        matches!(self, Self::Failed { .. })
    }

    pub fn cached_models(&self) -> usize {
        match self {
            Self::Updated(summary) => summary.total(),
            Self::Failed { cached_models, .. } | Self::Superseded { cached_models } => {
                *cached_models
            }
            Self::SkippedFresh | Self::SkippedDisabled | Self::RetryCoolingDown => 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderOutcome {
    pub provider: String,
    pub status: ProviderRefreshStatus,
    pub issues: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetadataStatus {
    Disabled,
    Fresh,
    Updated,
    Degraded(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheWriteStatus {
    Saved,
    SessionOnly(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshReport {
    pub cache: ModelsFile,
    pub outcomes: Vec<ProviderOutcome>,
    pub metadata: MetadataStatus,
    pub cache_write: CacheWriteStatus,
    /// Configuration generation used to produce this report. Hosts must check
    /// it before publishing a result into the running runtime.
    pub generation: u64,
    /// Why this refresh ran. Provenance, like `generation`: a host reporting a
    /// result has to know whether the user asked for it, and deriving that at
    /// the delivery point means re-establishing a fact the caller already had.
    /// A startup sweep and a keystroke are otherwise indistinguishable here.
    pub reason: RefreshReason,
}

impl RefreshReport {
    pub fn failed(&self) -> bool {
        self.outcomes.iter().any(|outcome| outcome.status.failed())
    }

    pub fn provider(&self, provider: &str) -> Option<&ProviderOutcome> {
        self.outcomes
            .iter()
            .find(|outcome| outcome.provider == provider)
    }
}

#[derive(Debug, Clone)]
struct ProviderWork {
    result: Result<DiscoveryResult, ModelSourceError>,
}

struct InFlight {
    id: u64,
    receiver: watch::Receiver<Option<ProviderWork>>,
    abort: tokio::task::AbortHandle,
}

#[derive(Clone)]
struct RefreshConfiguration {
    generation: u64,
    auto_refresh: bool,
    metadata_enrichment: bool,
    sources: BTreeMap<String, ConfiguredSource>,
    configuration_failures: BTreeMap<String, String>,
    metadata: MetadataAdapter,
}

struct RefreshInner {
    path: PathBuf,
    configuration: tokio::sync::RwLock<RefreshConfiguration>,
    commit: Mutex<()>,
    inflight: Mutex<BTreeMap<(String, u64), InFlight>>,
    next_inflight: Mutex<u64>,
    provider_slots: Arc<Semaphore>,
    automatic_failures: Mutex<BTreeMap<String, Instant>>,
}

/// Cloneable session service. It is safe for a picker action and a startup
/// refresh to overlap: the same provider joins one in-flight request.
#[derive(Clone)]
pub struct RefreshService {
    inner: Arc<RefreshInner>,
}

impl std::fmt::Debug for RefreshService {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RefreshService")
            .field("path", &self.inner.path)
            .finish()
    }
}

impl RefreshService {
    pub fn new(
        path: impl Into<PathBuf>,
        sources: Vec<ConfiguredSource>,
        failures: Vec<SourceFailure>,
        metadata: MetadataAdapter,
        auto_refresh: bool,
        metadata_enrichment: bool,
    ) -> Self {
        let sources = sources
            .into_iter()
            .map(|source| (source.source.provider().to_string(), source))
            .collect();
        let configuration_failures = failures
            .into_iter()
            .map(|failure| (failure.provider, failure.reason))
            .collect();
        Self {
            inner: Arc::new(RefreshInner {
                path: path.into(),
                configuration: tokio::sync::RwLock::new(RefreshConfiguration {
                    generation: 0,
                    auto_refresh,
                    metadata_enrichment,
                    sources,
                    configuration_failures,
                    metadata,
                }),
                commit: Mutex::new(()),
                inflight: Mutex::new(BTreeMap::new()),
                next_inflight: Mutex::new(0),
                provider_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_PROVIDERS)),
                automatic_failures: Mutex::new(BTreeMap::new()),
            }),
        }
    }

    pub fn from_config(
        path: impl Into<PathBuf>,
        config: &EngineConfig,
        credentials: &Credentials,
        client: reqwest::Client,
    ) -> Self {
        let (sources, failures) = configured_sources(client.clone(), config, credentials, None);
        Self::new(
            path,
            sources,
            failures,
            MetadataAdapter::new(client),
            config.model_catalog.auto_refresh,
            config.model_catalog.metadata_enrichment,
        )
    }

    pub async fn automatic_refresh_enabled(&self) -> bool {
        self.inner.configuration.read().await.auto_refresh
    }

    pub async fn configured_provider_names(&self) -> Vec<String> {
        let configuration = self.inner.configuration.read().await;
        configuration
            .sources
            .keys()
            .chain(configuration.configuration_failures.keys())
            .cloned()
            .collect()
    }

    /// Replace the configured source snapshot after provider setup commits its
    /// files. In-flight requests retain the source they started with; later
    /// picker and command refreshes use the new endpoints.
    pub async fn reconfigure(
        &self,
        config: &EngineConfig,
        credentials: &Credentials,
        client: reqwest::Client,
    ) -> Vec<String> {
        let _commit = self.inner.commit.lock().await;
        let (sources, failures) = configured_sources(client.clone(), config, credentials, None);
        let sources = sources
            .into_iter()
            .map(|source| (source.source.provider().to_string(), source))
            .collect();
        let configuration_failures = failures
            .into_iter()
            .map(|failure| (failure.provider, failure.reason))
            .collect();
        let mut configuration = self.inner.configuration.write().await;
        let generation = configuration.generation.saturating_add(1);
        *configuration = RefreshConfiguration {
            generation,
            auto_refresh: config.model_catalog.auto_refresh,
            metadata_enrichment: config.model_catalog.metadata_enrichment,
            sources,
            configuration_failures,
            metadata: MetadataAdapter::new(client),
        };
        self.inner.automatic_failures.lock().await.clear();
        configuration
            .sources
            .keys()
            .chain(configuration.configuration_failures.keys())
            .cloned()
            .collect()
    }

    pub async fn generation_is_current(&self, generation: u64) -> bool {
        self.inner.configuration.read().await.generation == generation
    }

    /// Abort provider tasks owned by this session. The host calls this after
    /// stopping its event loop; keeping an abort handle here matters because
    /// the shared in-flight task otherwise outlives the refresh effect that
    /// was waiting on it.
    pub async fn cancel_all(&self) {
        let mut inflight = self.inner.inflight.lock().await;
        let tasks = std::mem::take(&mut *inflight)
            .into_values()
            .map(|work| work.abort)
            .collect::<Vec<_>>();
        drop(inflight);
        for task in tasks {
            task.abort();
        }
    }

    pub async fn refresh(&self, scope: RefreshScope, reason: RefreshReason) -> RefreshReport {
        let explicit = reason.is_explicit();
        let initial = super::load(&self.inner.path);
        let configuration = self.inner.configuration.read().await.clone();
        let generation = configuration.generation;
        let requested = requested_names(&scope, &configuration);
        let mut outcomes = configuration_outcomes(&requested, &initial, &configuration);

        let mut to_fetch = Vec::new();
        for provider in requested {
            if configuration.configuration_failures.contains_key(&provider) {
                continue;
            }
            let Some(source) = configuration.sources.get(&provider).cloned() else {
                continue;
            };
            if !explicit && !configuration.auto_refresh {
                outcomes.push(ProviderOutcome {
                    provider,
                    status: ProviderRefreshStatus::SkippedDisabled,
                    issues: Vec::new(),
                });
                continue;
            }
            if !explicit && self.in_retry_cooldown(&provider).await {
                outcomes.push(ProviderOutcome {
                    provider,
                    status: ProviderRefreshStatus::RetryCoolingDown,
                    issues: Vec::new(),
                });
                continue;
            }
            let stale_after = stale_after(&provider);
            if !explicit && !initial.provider_is_stale(&provider, stale_after) {
                outcomes.push(ProviderOutcome {
                    provider,
                    status: ProviderRefreshStatus::SkippedFresh,
                    issues: Vec::new(),
                });
                continue;
            }
            to_fetch.push(source);
        }

        if to_fetch.is_empty() {
            return RefreshReport {
                cache: initial,
                outcomes,
                metadata: if configuration.metadata_enrichment {
                    MetadataStatus::Fresh
                } else {
                    MetadataStatus::Disabled
                },
                cache_write: CacheWriteStatus::Saved,
                generation,
                reason,
            };
        }

        let provider_names = to_fetch
            .iter()
            .map(|source| source.source.provider().to_string())
            .collect::<Vec<_>>();
        let reservation = match super::update(&self.inner.path, |cache| {
            Ok(cache.reserve_refresh(provider_names.clone()))
        }) {
            Ok(order) => Some(order),
            Err(error) => {
                tracing::warn!(%error, "could not reserve model refresh ordering");
                None
            }
        };

        let fetched = stream::iter(to_fetch.iter().cloned().map(|source| {
            let service = self.clone();
            async move {
                let provider = source.source.provider().to_string();
                let work = service.discover(source, generation).await;
                (provider, work)
            }
        }))
        .buffer_unordered(MAX_CONCURRENT_PROVIDERS)
        .collect::<Vec<_>>()
        .await;

        let metadata_needed = configuration.metadata_enrichment
            && to_fetch
                .iter()
                .any(|source| source.metadata_provider.is_some());
        let mut metadata_status = if configuration.metadata_enrichment {
            MetadataStatus::Fresh
        } else {
            MetadataStatus::Disabled
        };
        let metadata_result = if metadata_needed
            && initial.metadata_is_stale(super::metadata::METADATA_TTL)
        {
            match tokio::time::timeout(METADATA_DEADLINE, configuration.metadata.fetch()).await {
                Ok(Ok(result)) => {
                    metadata_status = MetadataStatus::Updated;
                    Some(result)
                }
                Ok(Err(error)) => {
                    metadata_status = MetadataStatus::Degraded(error.to_string());
                    None
                }
                Err(_) => {
                    metadata_status =
                        MetadataStatus::Degraded("metadata request timed out".to_string());
                    None
                }
            }
        } else {
            None
        };

        let mut cache = super::load(&self.inner.path);
        if let Some(metadata) = &metadata_result {
            cache.metadata.extend(metadata.entries.clone());
            cache.metadata_checked_at = Some(super::cache::now_unix());
        }
        let mut applied = Vec::new();
        for (provider, work) in fetched {
            match work.result {
                Ok(mut discovery) => {
                    if configuration.metadata_enrichment
                        && let Some(source) = configuration.sources.get(&provider)
                        && let Some(metadata_provider) = &source.metadata_provider
                    {
                        enrich_discovery(
                            &provider,
                            metadata_provider,
                            &mut discovery,
                            &cache,
                            source.source.allows_metadata_context_limit(),
                        );
                    }
                    let summary = apply_discovery(&mut cache, &provider, &discovery);
                    let issues = discovery.issues.clone();
                    self.clear_failure(&provider).await;
                    applied.push((
                        provider,
                        ProviderRefreshStatus::Updated(summary),
                        issues,
                        Some(discovery),
                    ));
                }
                Err(error) => {
                    let kind = if matches!(error, ModelSourceError::Unsupported { .. }) {
                        ProviderFailureKind::Unsupported
                    } else {
                        ProviderFailureKind::Provider
                    };
                    self.record_failure(&provider).await;
                    applied.push((
                        provider.clone(),
                        ProviderRefreshStatus::Failed {
                            kind,
                            reason: error.to_string(),
                            cached_models: cache.providers.get(&provider).map_or(0, BTreeMap::len),
                        },
                        Vec::new(),
                        None,
                    ));
                }
            }
        }

        let reservation_failed = reservation.is_none();
        let (apply_result, generation_changed) = if let Some(order) = reservation {
            // Provider setup can replace the source while this request is on
            // the network. Serializing reconfiguration with this check and
            // the cache merge makes the generation decision authoritative.
            let _commit = self.inner.commit.lock().await;
            let generation_changed = self.inner.configuration.read().await.generation != generation;
            let result = if generation_changed {
                Ok(Vec::new())
            } else {
                super::update(&self.inner.path, |latest| {
                    if let Some(metadata) = &metadata_result {
                        latest.metadata.extend(metadata.entries.clone());
                        latest.metadata_checked_at = Some(super::cache::now_unix());
                    }
                    let mut superseded = Vec::new();
                    for (provider, status, _, discovery) in &applied {
                        let ProviderRefreshStatus::Updated(_) = status else {
                            continue;
                        };
                        if latest.provider_request_order.get(provider).copied() != Some(order) {
                            superseded.push(provider.clone());
                            continue;
                        }
                        if let Some(discovery) = discovery {
                            apply_discovery(latest, provider, discovery);
                        }
                    }
                    Ok(superseded)
                })
            };
            (result, generation_changed)
        } else {
            (Ok(Vec::new()), false)
        };

        let mut superseded = Vec::new();
        if generation_changed {
            superseded.extend(applied.iter().filter_map(|(provider, status, _, _)| {
                matches!(status, ProviderRefreshStatus::Updated(_)).then_some(provider.clone())
            }));
        }
        let apply_succeeded = apply_result.is_ok();
        let cache_write = match apply_result {
            Ok(providers) => {
                superseded.extend(providers);
                if generation_changed {
                    CacheWriteStatus::SessionOnly(
                        "provider configuration changed during refresh; result was discarded"
                            .to_string(),
                    )
                } else if reservation_failed {
                    CacheWriteStatus::SessionOnly(
                        "refresh ordering could not be recorded; result is session-only"
                            .to_string(),
                    )
                } else {
                    CacheWriteStatus::Saved
                }
            }
            Err(error) => CacheWriteStatus::SessionOnly(error.to_string()),
        };
        if apply_succeeded && !reservation_failed {
            // The lock closure merged only the affected provider slices into
            // the newest file. Return that post-merge view to the host so a
            // concurrent provider completion is not lost when it is published
            // into the running session.
            cache = super::load(&self.inner.path);
        }
        for (provider, mut status, issues, _) in applied {
            if superseded.iter().any(|name| name == &provider) {
                status = ProviderRefreshStatus::Superseded {
                    cached_models: cache.providers.get(&provider).map_or(0, BTreeMap::len),
                };
            }
            outcomes.push(ProviderOutcome {
                provider,
                status,
                issues: issues.into_iter().map(|issue| issue.reason).collect(),
            });
        }
        outcomes.sort_by(|left, right| left.provider.cmp(&right.provider));
        RefreshReport {
            cache,
            outcomes,
            metadata: metadata_status,
            cache_write,
            generation,
            reason,
        }
    }

    async fn discover(&self, source: ConfiguredSource, generation: u64) -> ProviderWork {
        let provider = source.source.provider().to_string();
        let key = (provider.clone(), generation);
        let inflight = self.inner.inflight.lock().await;
        if let Some(existing) = inflight.get(&key) {
            let mut receiver = existing.receiver.clone();
            drop(inflight);
            return wait_for_work(&mut receiver).await;
        }
        drop(inflight);

        let permit = match Arc::clone(&self.inner.provider_slots).acquire_owned().await {
            Ok(permit) => permit,
            Err(_) => {
                return ProviderWork {
                    result: Err(ModelSourceError::Transport {
                        provider,
                        kind: "refresh concurrency limit closed",
                    }),
                };
            }
        };

        // Another request for this generation may have inserted the work while
        // this caller waited for a global provider slot. Re-check before
        // starting a second network request.
        let mut inflight = self.inner.inflight.lock().await;
        if let Some(existing) = inflight.get(&key) {
            let mut receiver = existing.receiver.clone();
            drop(inflight);
            drop(permit);
            return wait_for_work(&mut receiver).await;
        }
        let mut next = self.inner.next_inflight.lock().await;
        *next = next.saturating_add(1);
        let id = *next;
        drop(next);
        let (sender, mut receiver) = watch::channel(None);
        let inner = Arc::clone(&self.inner);
        let task_source = source.source;
        let task_provider = provider.clone();
        let task_key = key.clone();
        let task = tokio::spawn(async move {
            let _permit = permit;
            let result = match tokio::time::timeout(PROVIDER_DEADLINE, task_source.discover()).await
            {
                Ok(result) => result,
                Err(_) => Err(ModelSourceError::Transport {
                    provider: task_provider.clone(),
                    kind: "timeout",
                }),
            };
            if sender
                .send(Some(ProviderWork {
                    result: result.clone(),
                }))
                .is_err()
            {
                tracing::debug!(provider = %task_provider, "model refresh completed after all waiters left");
            }
            let mut map = inner.inflight.lock().await;
            if map.get(&task_key).is_some_and(|work| work.id == id) {
                map.remove(&task_key);
            }
        });
        inflight.insert(
            key,
            InFlight {
                id,
                receiver: receiver.clone(),
                abort: task.abort_handle(),
            },
        );
        drop(inflight);
        wait_for_work(&mut receiver).await
    }

    async fn in_retry_cooldown(&self, provider: &str) -> bool {
        self.inner
            .automatic_failures
            .lock()
            .await
            .get(provider)
            .is_some_and(|failed| failed.elapsed() < AUTOMATIC_RETRY_COOLDOWN)
    }

    async fn record_failure(&self, provider: &str) {
        self.inner
            .automatic_failures
            .lock()
            .await
            .insert(provider.to_string(), Instant::now());
    }

    async fn clear_failure(&self, provider: &str) {
        self.inner.automatic_failures.lock().await.remove(provider);
    }
}

fn requested_names(scope: &RefreshScope, configuration: &RefreshConfiguration) -> Vec<String> {
    match scope {
        RefreshScope::All => configuration
            .sources
            .keys()
            .chain(configuration.configuration_failures.keys())
            .cloned()
            .collect(),
        RefreshScope::Provider(provider) => vec![provider.as_str().to_string()],
    }
}

fn configuration_outcomes(
    requested: &[String],
    cache: &ModelsFile,
    configuration: &RefreshConfiguration,
) -> Vec<ProviderOutcome> {
    requested
        .iter()
        .filter_map(|provider| {
            if let Some(reason) = configuration.configuration_failures.get(provider) {
                return Some(ProviderOutcome {
                    provider: provider.clone(),
                    status: ProviderRefreshStatus::Failed {
                        kind: ProviderFailureKind::Configuration,
                        reason: reason.clone(),
                        cached_models: cache.providers.get(provider).map_or(0, BTreeMap::len),
                    },
                    issues: Vec::new(),
                });
            }
            if !configuration.sources.contains_key(provider) {
                return Some(ProviderOutcome {
                    provider: provider.clone(),
                    status: ProviderRefreshStatus::Failed {
                        kind: ProviderFailureKind::Configuration,
                        reason: "provider is not configured".to_string(),
                        cached_models: cache.providers.get(provider).map_or(0, BTreeMap::len),
                    },
                    issues: Vec::new(),
                });
            }
            None
        })
        .collect()
}

async fn wait_for_work(receiver: &mut watch::Receiver<Option<ProviderWork>>) -> ProviderWork {
    loop {
        if let Some(work) = receiver.borrow().clone() {
            return work;
        }
        if receiver.changed().await.is_err() {
            return ProviderWork {
                result: Err(ModelSourceError::Transport {
                    provider: "model catalog".to_string(),
                    kind: "refresh task ended",
                }),
            };
        }
    }
}

fn stale_after(provider: &str) -> Duration {
    if provider == "lmstudio" {
        LM_STUDIO_STALE_AFTER
    } else {
        HOSTED_STALE_AFTER
    }
}

fn enrich_discovery(
    provider: &str,
    metadata_provider: &MetadataProvider,
    discovery: &mut DiscoveryResult,
    cache: &ModelsFile,
    allows_metadata_context_limit: bool,
) {
    for entry in &mut discovery.entries {
        let key = super::metadata::exact_key(metadata_provider, entry.id.as_str());
        if let Some(metadata) = cache.metadata.get(&key) {
            let runtime_context = entry.facts.max_context_size;
            super::metadata::enrich(provider, entry.id.as_str(), &mut entry.facts, metadata);
            if !allows_metadata_context_limit {
                entry.facts.max_context_size = runtime_context;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use async_trait::async_trait;
    use tempfile::tempdir;
    use tokio::sync::Notify;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::super::{
        CachedModel, ConfiguredSource, DiscoveredModel, ModelSource, UpstreamModelId,
    };
    use super::*;
    use crate::config::CapabilityEvidence;
    use crate::config::EngineConfig;
    use crate::credentials::Credentials;

    #[derive(Debug, Clone)]
    struct TestSource {
        provider: String,
        result: Result<DiscoveryResult, ModelSourceError>,
        calls: Arc<AtomicUsize>,
        gate: Option<Arc<Notify>>,
    }

    #[async_trait]
    impl ModelSource for TestSource {
        fn provider(&self) -> &str {
            &self.provider
        }

        async fn discover(&self) -> Result<DiscoveryResult, ModelSourceError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(gate) = &self.gate {
                gate.notified().await;
            }
            self.result.clone()
        }
    }

    #[derive(Debug)]
    struct BlockingSource {
        started: Arc<AtomicBool>,
        dropped: Arc<AtomicBool>,
    }

    #[derive(Debug)]
    struct DropSignal(Arc<AtomicBool>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl ModelSource for BlockingSource {
        fn provider(&self) -> &str {
            "openrouter"
        }

        async fn discover(&self) -> Result<DiscoveryResult, ModelSourceError> {
            self.started.store(true, Ordering::SeqCst);
            let _signal = DropSignal(Arc::clone(&self.dropped));
            std::future::pending::<Result<DiscoveryResult, ModelSourceError>>().await
        }
    }

    fn source(
        provider: &str,
        model: &str,
        calls: Arc<AtomicUsize>,
        gate: Option<Arc<Notify>>,
    ) -> ConfiguredSource {
        ConfiguredSource {
            source: Arc::new(TestSource {
                provider: provider.to_string(),
                result: Ok(DiscoveryResult::complete(vec![DiscoveredModel {
                    id: UpstreamModelId::new(model).expect("test model id"),
                    facts: CachedModel {
                        display_name: Some(model.to_string()),
                        tool_support: CapabilityEvidence::Supported,
                        ..CachedModel::default()
                    },
                }])),
                calls,
                gate,
            }),
            metadata_provider: None,
        }
    }

    fn failing_source(provider: &str, calls: Arc<AtomicUsize>) -> ConfiguredSource {
        ConfiguredSource {
            source: Arc::new(TestSource {
                provider: provider.to_string(),
                result: Err(ModelSourceError::Status {
                    provider: provider.to_string(),
                    status: 503,
                }),
                calls,
                gate: None,
            }),
            metadata_provider: None,
        }
    }

    fn service(path: &std::path::Path, sources: Vec<ConfiguredSource>) -> RefreshService {
        RefreshService::new(
            path,
            sources,
            Vec::new(),
            MetadataAdapter::with_url(reqwest::Client::new(), "http://127.0.0.1:1/metadata"),
            true,
            false,
        )
    }

    #[test]
    fn stale_windows_are_provider_specific() {
        assert_eq!(stale_after("lmstudio"), Duration::from_secs(60));
        assert_eq!(stale_after("openrouter"), Duration::from_secs(86_400));
    }

    #[test]
    fn explicit_reasons_bypass_automatic_checks() {
        assert!(RefreshReason::Command.is_explicit());
        assert!(!RefreshReason::PickerOpen.is_explicit());
    }

    #[tokio::test]
    async fn automatic_refresh_checks_each_provider_timestamp_independently() {
        let directory = tempdir().expect("temp dir");
        let path = directory.path().join("models.toml");
        let mut cache = ModelsFile::default();
        cache
            .provider_checked_at
            .insert("openrouter".to_string(), super::super::cache::now_unix());
        super::super::store(&path, &cache).expect("seed cache");
        let openrouter_calls = Arc::new(AtomicUsize::new(0));
        let opencode_calls = Arc::new(AtomicUsize::new(0));
        let service = service(
            &path,
            vec![
                source("openrouter", "fresh", Arc::clone(&openrouter_calls), None),
                source("opencode", "stale", Arc::clone(&opencode_calls), None),
            ],
        );

        let report = service
            .refresh(RefreshScope::All, RefreshReason::Startup)
            .await;

        assert!(matches!(
            report.provider("openrouter").map(|outcome| &outcome.status),
            Some(ProviderRefreshStatus::SkippedFresh)
        ));
        assert!(matches!(
            report.provider("opencode").map(|outcome| &outcome.status),
            Some(ProviderRefreshStatus::Updated(_))
        ));
        assert_eq!(openrouter_calls.load(Ordering::SeqCst), 0);
        assert_eq!(opencode_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn partial_success_persists_successful_providers_and_keeps_failures_cached() {
        let directory = tempdir().expect("temp dir");
        let path = directory.path().join("models.toml");
        let mut cache = ModelsFile::default();
        super::super::apply_sync(
            &mut cache,
            "opencode",
            vec![("cached".to_string(), CachedModel::default())],
        );
        super::super::store(&path, &cache).expect("seed cache");
        let good_calls = Arc::new(AtomicUsize::new(0));
        let bad_calls = Arc::new(AtomicUsize::new(0));
        let service = service(
            &path,
            vec![
                source("openrouter", "new", Arc::clone(&good_calls), None),
                failing_source("opencode", Arc::clone(&bad_calls)),
            ],
        );

        let report = service
            .refresh(RefreshScope::All, RefreshReason::Command)
            .await;

        assert!(report.failed());
        assert!(matches!(
            report.provider("openrouter").map(|outcome| &outcome.status),
            Some(ProviderRefreshStatus::Updated(_))
        ));
        assert!(matches!(
            report.provider("opencode").map(|outcome| &outcome.status),
            Some(ProviderRefreshStatus::Failed {
                cached_models: 1,
                ..
            })
        ));
        let persisted = super::super::load(&path);
        assert!(persisted.providers["openrouter"].contains_key("new"));
        assert!(persisted.providers["opencode"].contains_key("cached"));
        assert_eq!(good_calls.load(Ordering::SeqCst), 1);
        assert_eq!(bad_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn configured_refresh_uses_the_stored_credential_at_the_discovery_boundary() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("authorization", "Bearer stored-secret"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "stored-model"}]
            })))
            .mount(&server)
            .await;

        let config: EngineConfig = toml::from_str(&format!(
            r#"
            [providers.openrouter]
            base_url = "{}/v1"
            api_key_env = "PLUTO_MODEL_SYNC_STORED_CREDENTIAL_9F4B"

            [model_catalog]
            metadata_enrichment = false
            "#,
            server.uri()
        ))
        .expect("test config");
        let mut credentials = Credentials::default();
        credentials.set("openrouter", "stored-secret");
        let directory = tempdir().expect("temp dir");
        let path = directory.path().join("models.toml");
        let service =
            RefreshService::from_config(&path, &config, &credentials, reqwest::Client::new());

        let report = service
            .refresh(
                RefreshScope::Provider("openrouter".into()),
                RefreshReason::Command,
            )
            .await;

        assert!(matches!(
            report.provider("openrouter").map(|outcome| &outcome.status),
            Some(ProviderRefreshStatus::Updated(_))
        ));
        assert!(report.cache.providers["openrouter"].contains_key("stored-model"));
    }

    #[tokio::test]
    async fn overlapping_refreshes_share_one_provider_request() {
        let directory = tempdir().expect("temp dir");
        let path = directory.path().join("models.toml");
        let calls = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(Notify::new());
        let service = service(
            &path,
            vec![source(
                "openrouter",
                "shared",
                Arc::clone(&calls),
                Some(Arc::clone(&gate)),
            )],
        );

        let first = tokio::spawn({
            let service = service.clone();
            async move {
                service
                    .refresh(RefreshScope::All, RefreshReason::Command)
                    .await
            }
        });
        while calls.load(Ordering::SeqCst) != 1 {
            tokio::task::yield_now().await;
        }
        let second = tokio::spawn({
            let service = service.clone();
            async move {
                service
                    .refresh(RefreshScope::All, RefreshReason::PickerAction)
                    .await
            }
        });
        tokio::task::yield_now().await;
        gate.notify_waiters();
        let _ = first.await.expect("first refresh");
        let _ = second.await.expect("second refresh");

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(super::super::load(&path).providers["openrouter"].contains_key("shared"));
    }

    #[tokio::test]
    async fn cancel_all_aborts_the_shared_provider_request() {
        let directory = tempdir().expect("temp dir");
        let path = directory.path().join("models.toml");
        let started = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let service = service(
            &path,
            vec![ConfiguredSource {
                source: Arc::new(BlockingSource {
                    started: Arc::clone(&started),
                    dropped: Arc::clone(&dropped),
                }),
                metadata_provider: None,
            }],
        );

        let refresh = tokio::spawn({
            let service = service.clone();
            async move {
                service
                    .refresh(RefreshScope::All, RefreshReason::Command)
                    .await
            }
        });
        while !started.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
        service.cancel_all().await;

        let report = refresh.await.expect("refresh task");
        assert!(report.failed());
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn an_older_completion_cannot_overwrite_a_newer_commit() {
        let directory = tempdir().expect("temp dir");
        let path = directory.path().join("models.toml");
        let slow_gate = Arc::new(Notify::new());
        let slow_calls = Arc::new(AtomicUsize::new(0));
        let fast_calls = Arc::new(AtomicUsize::new(0));
        let slow = service(
            &path,
            vec![source(
                "openrouter",
                "old",
                Arc::clone(&slow_calls),
                Some(Arc::clone(&slow_gate)),
            )],
        );
        let fast = service(
            &path,
            vec![source("openrouter", "new", Arc::clone(&fast_calls), None)],
        );

        let older = tokio::spawn(async move {
            slow.refresh(RefreshScope::All, RefreshReason::Command)
                .await
        });
        while slow_calls.load(Ordering::SeqCst) != 1 {
            tokio::task::yield_now().await;
        }
        let newer = fast
            .refresh(RefreshScope::All, RefreshReason::Command)
            .await;
        assert!(matches!(
            newer.provider("openrouter").map(|outcome| &outcome.status),
            Some(ProviderRefreshStatus::Updated(_))
        ));
        slow_gate.notify_waiters();
        let older = older.await.expect("older refresh");

        assert!(matches!(
            older.provider("openrouter").map(|outcome| &outcome.status),
            Some(ProviderRefreshStatus::Superseded { .. })
        ));
        assert_eq!(fast_calls.load(Ordering::SeqCst), 1);
        let persisted = super::super::load(&path);
        assert!(persisted.providers["openrouter"].contains_key("new"));
        assert!(!persisted.providers["openrouter"].contains_key("old"));
    }

    #[tokio::test]
    async fn a_refresh_started_before_reconfiguration_is_discarded() {
        let directory = tempdir().expect("temp dir");
        let path = directory.path().join("models.toml");
        let gate = Arc::new(Notify::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let service = service(
            &path,
            vec![source(
                "openrouter",
                "old-endpoint-model",
                Arc::clone(&calls),
                Some(Arc::clone(&gate)),
            )],
        );

        let pending = tokio::spawn({
            let service = service.clone();
            async move {
                service
                    .refresh(RefreshScope::All, RefreshReason::Command)
                    .await
            }
        });
        while calls.load(Ordering::SeqCst) != 1 {
            tokio::task::yield_now().await;
        }
        let names = service
            .reconfigure(
                &EngineConfig::default(),
                &Credentials::default(),
                reqwest::Client::new(),
            )
            .await;
        assert!(names.is_empty());
        gate.notify_waiters();
        let report = pending.await.expect("refresh");

        assert!(matches!(
            report.provider("openrouter").map(|outcome| &outcome.status),
            Some(ProviderRefreshStatus::Superseded { .. })
        ));
        assert!(matches!(
            report.cache_write,
            CacheWriteStatus::SessionOnly(_)
        ));
        assert!(super::super::load(&path).providers.is_empty());
    }

    #[tokio::test]
    async fn unavailable_metadata_degrades_enrichment_without_discarding_discovery() {
        let directory = tempdir().expect("temp dir");
        let path = directory.path().join("models.toml");
        let metadata_server = MockServer::start().await;
        Mock::given(wiremock::matchers::method("GET"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&metadata_server)
            .await;
        let calls = Arc::new(AtomicUsize::new(0));
        let mut configured = source("openrouter", "available", calls, None);
        configured.metadata_provider = Some(MetadataProvider::new("openrouter").expect("provider"));
        let service = RefreshService::new(
            &path,
            vec![configured],
            Vec::new(),
            MetadataAdapter::with_url(reqwest::Client::new(), metadata_server.uri()),
            true,
            true,
        );

        let report = service
            .refresh(RefreshScope::All, RefreshReason::Command)
            .await;

        assert!(matches!(report.metadata, MetadataStatus::Degraded(_)));
        assert!(matches!(
            report.provider("openrouter").map(|outcome| &outcome.status),
            Some(ProviderRefreshStatus::Updated(_))
        ));
        assert!(report.cache.providers["openrouter"].contains_key("available"));
    }
    #[tokio::test]
    async fn local_discovery_does_not_replace_unknown_runtime_context_with_metadata() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"data":[{"id":"local"}]})),
            )
            .mount(&server)
            .await;
        let directory = tempdir().unwrap();
        let path = directory.path().join("models.toml");
        let mapping = MetadataProvider::new("lmstudio").unwrap();
        let mut cache = ModelsFile::default();
        cache.metadata_checked_at = Some(super::super::cache::now_unix());
        cache.metadata.insert(
            super::super::metadata::exact_key(&mapping, "local"),
            super::super::CachedMetadata {
                max_context_size: Some(999999),
                display_name: Some("Exact local metadata".into()),
                ..Default::default()
            },
        );
        super::super::store(&path, &cache).unwrap();
        let refresh = RefreshService::new(
            &path,
            vec![ConfiguredSource {
                source: Arc::new(super::super::LmStudioSource::new(
                    reqwest::Client::new(),
                    "lmstudio",
                    format!("{}/v1", server.uri()),
                    None,
                )),
                metadata_provider: Some(mapping),
            }],
            vec![],
            MetadataAdapter::with_url(reqwest::Client::new(), format!("{}/metadata", server.uri())),
            true,
            true,
        );
        let report = refresh
            .refresh(RefreshScope::All, RefreshReason::Command)
            .await;
        assert!(!report.failed());
        let facts = &report.cache.providers["lmstudio"]["local"];
        assert_eq!(facts.display_name.as_deref(), Some("Exact local metadata"));
        assert_eq!(facts.max_context_size, None);
        assert!(matches!(report.metadata, MetadataStatus::Fresh));
        assert!(
            !server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .any(|r| r.url.path() == "/metadata")
        );
    }

    #[tokio::test]
    async fn provider_deadline_retains_cache_and_automatic_failure_cools_down() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("models.toml");
        let mut cache = ModelsFile::default();
        super::super::apply_sync(
            &mut cache,
            "openrouter",
            vec![("old".into(), CachedModel::default())],
        );
        super::super::store(&path, &cache).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let refresh = service(
            &path,
            vec![source(
                "openrouter",
                "new",
                calls.clone(),
                Some(Arc::new(Notify::new())),
            )],
        );
        let report = refresh
            .refresh(RefreshScope::All, RefreshReason::Command)
            .await;
        assert!(report.failed());
        assert!(report.cache.providers["openrouter"].contains_key("old"));
        assert_eq!(report.cache.provider_checked_at, cache.provider_checked_at);
        assert!(
            matches!(&report.outcomes[0].status, ProviderRefreshStatus::Failed { reason, .. } if reason.contains("timeout"))
        );
        let retry = refresh
            .refresh(RefreshScope::All, RefreshReason::PickerOpen)
            .await;
        assert!(matches!(
            retry.outcomes[0].status,
            ProviderRefreshStatus::RetryCoolingDown
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
