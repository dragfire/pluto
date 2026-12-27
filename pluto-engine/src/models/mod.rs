//! Provider model discovery, metadata enrichment, and the machine-owned cache.
//!
//! Adapters own vendor wire types. The rest of the application sees only
//! normalized facts, explicit capability evidence, and typed refresh results.

mod cache;
mod lmstudio;
mod metadata;
mod opencode;
mod opencode_go;
mod openrouter;
mod refresh;

pub use cache::{
    CURRENT_SCHEMA_VERSION, CacheLock, CacheLockError, CacheWriteError, CachedMetadata,
    CachedModel, ModelsFile, load, lock, store, update,
};
pub use lmstudio::LmStudioSource;
pub use metadata::{MetadataAdapter, MetadataError, MetadataProvider, MetadataResult};
pub use opencode::OpenCodeSource;
pub use opencode_go::OpenCodeGoSource;
pub use openrouter::OpenRouterSource;
pub use refresh::{
    AUTOMATIC_RETRY_COOLDOWN, CacheWriteStatus, HOSTED_STALE_AFTER, LM_STUDIO_STALE_AFTER,
    MAX_CONCURRENT_PROVIDERS, METADATA_DEADLINE, MetadataStatus, PROVIDER_DEADLINE,
    ProviderFailureKind, ProviderOutcome, ProviderRefreshStatus, RefreshReason, RefreshReport,
    RefreshScope, RefreshService,
};

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;

use crate::config::{CapabilityEvidence, EngineConfig, ModelCapability, ReasoningStyle};
use crate::credentials::{Credentials, SecretString};
use crate::providers::ProviderKind;
use metadata::provider_mapping;

/// Stable provider identifier at the discovery boundary.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProviderId(String);

impl ProviderId {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for ProviderId {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl From<&str> for ProviderId {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Upstream model id at the adapter boundary. It is intentionally not the
/// picker id (`provider/model`), because the provider owns the wire id.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UpstreamModelId(String);

impl UpstreamModelId {
    pub fn new(value: impl Into<String>) -> Option<Self> {
        let value = value.into();
        (!value.trim().is_empty()).then_some(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<UpstreamModelId> for String {
    fn from(value: UpstreamModelId) -> Self {
        value.0
    }
}

/// One normalized provider entry and its facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredModel {
    pub id: UpstreamModelId,
    pub facts: CachedModel,
}

/// Why a model was rejected while valid siblings were retained.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryIssue {
    pub model: Option<String>,
    pub reason: String,
}

/// Whether the adapter verified the complete provider enumeration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnumerationStatus {
    Complete,
    Incomplete,
}

impl EnumerationStatus {
    pub fn is_complete(self) -> bool {
        matches!(self, Self::Complete)
    }
}

/// Provider discovery is richer than a model vector: malformed siblings and
/// incomplete pages must be visible to the cache merge policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryResult {
    pub entries: Vec<DiscoveredModel>,
    pub issues: Vec<DiscoveryIssue>,
    pub enumeration: EnumerationStatus,
}

impl DiscoveryResult {
    pub fn complete(entries: Vec<DiscoveredModel>) -> Self {
        Self {
            entries,
            issues: Vec::new(),
            enumeration: EnumerationStatus::Complete,
        }
    }

    pub fn incomplete(entries: Vec<DiscoveredModel>, issues: Vec<DiscoveryIssue>) -> Self {
        Self {
            entries,
            issues,
            enumeration: EnumerationStatus::Incomplete,
        }
    }
}

/// A provider that can enumerate the models it serves.
#[async_trait]
pub trait ModelSource: Send + Sync + std::fmt::Debug {
    fn provider(&self) -> &str;

    async fn discover(&self) -> Result<DiscoveryResult, ModelSourceError>;

    /// Local instance limits must come from the runtime, not a model catalog.
    fn allows_metadata_context_limit(&self) -> bool {
        true
    }

    /// Compatibility projection for callers that only need valid entries.
    async fn fetch(&self) -> Result<Vec<(String, CachedModel)>, ModelSourceError> {
        Ok(self
            .discover()
            .await?
            .entries
            .into_iter()
            .map(|entry| (entry.id.into(), entry.facts))
            .collect())
    }

    /// Ask the provider whether the credential this source holds is usable.
    /// Providers without a management endpoint return `Unsupported`.
    async fn verify_credential(&self) -> Result<CredentialCheck, ModelSourceError> {
        Ok(CredentialCheck::Unsupported)
    }
}

/// Build the explicit source for a provider endpoint. Built-ins are classified
/// once; every other configured endpoint becomes the compatible adapter.
pub fn source_for(
    client: reqwest::Client,
    provider: impl Into<String>,
    base_url: impl Into<String>,
    api_key: Option<SecretString>,
) -> Result<Box<dyn ModelSource>, ModelSourceError> {
    let provider = provider.into();
    source_for_classified(
        client,
        crate::providers::classify_endpoint(&provider),
        &provider,
        base_url.into(),
        api_key,
    )
}

fn source_for_classified(
    client: reqwest::Client,
    kind: crate::providers::EndpointKind<'_>,
    provider: &str,
    base_url: String,
    api_key: Option<SecretString>,
) -> Result<Box<dyn ModelSource>, ModelSourceError> {
    use crate::providers::EndpointKind;
    Ok(match kind {
        EndpointKind::BuiltIn(ProviderKind::Openrouter) => {
            Box::new(OpenRouterSource::new(client, provider, base_url, api_key))
        }
        EndpointKind::BuiltIn(ProviderKind::Opencode) => {
            Box::new(OpenCodeSource::new(client, provider, base_url, api_key))
        }
        EndpointKind::BuiltIn(ProviderKind::OpencodeGo) => {
            Box::new(OpenCodeGoSource::new(client, provider, base_url, api_key))
        }
        EndpointKind::BuiltIn(ProviderKind::Lmstudio) => {
            Box::new(LmStudioSource::new(client, provider, base_url, api_key))
        }
        EndpointKind::Custom(_) => {
            Box::new(CompatibleSource::new(client, provider, base_url, api_key))
        }
        EndpointKind::Retired(_) => {
            return Err(ModelSourceError::InvalidConfiguration {
                provider: provider.into(),
                reason: "provider is no longer implemented",
            });
        }
    })
}

/// A configured source together with its exact models.dev mapping. The
/// endpoint and credential were resolved through the same provider helpers as
/// inference before this value was constructed.
#[derive(Debug, Clone)]
pub struct ConfiguredSource {
    pub source: Arc<dyn ModelSource>,
    pub metadata_provider: Option<MetadataProvider>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceFailure {
    pub provider: String,
    pub reason: String,
}

/// Build every configured discovery source independently. A malformed
/// endpoint is returned beside usable sources so callers can report all
/// requested outcomes and still refresh the providers that work.
pub fn configured_sources(
    client: reqwest::Client,
    config: &EngineConfig,
    credentials: &Credentials,
    requested: Option<&str>,
) -> (Vec<ConfiguredSource>, Vec<SourceFailure>) {
    let mut sources = Vec::new();
    let mut failures = Vec::new();
    let mut saw_requested = false;

    for (name, endpoint) in config.providers.iter() {
        if requested.is_some_and(|requested| requested != name) {
            continue;
        }
        saw_requested = true;

        let kind = crate::providers::classify_endpoint(name);
        let (base_url, api_key_env) = match kind {
            crate::providers::EndpointKind::BuiltIn(kind) => (
                endpoint
                    .base_url
                    .clone()
                    .unwrap_or_else(|| kind.default_base_url().to_string()),
                endpoint
                    .api_key_env
                    .clone()
                    .unwrap_or_else(|| kind.credential_env().to_string()),
            ),
            crate::providers::EndpointKind::Retired(_) => {
                failures.push(SourceFailure {
                    provider: name.to_string(),
                    reason: "provider is no longer implemented".to_string(),
                });
                continue;
            }
            crate::providers::EndpointKind::Custom(_) => {
                if endpoint.provider_type != "openai" {
                    failures.push(SourceFailure {
                        provider: name.to_string(),
                        reason: format!(
                            "type {:?}; only \"openai\" is implemented",
                            endpoint.provider_type
                        ),
                    });
                    continue;
                }
                let Some(base_url) = endpoint.base_url.clone() else {
                    failures.push(SourceFailure {
                        provider: name.to_string(),
                        reason: "missing base_url".to_string(),
                    });
                    continue;
                };
                let api_key_env = endpoint
                    .api_key_env
                    .clone()
                    .unwrap_or_else(|| format!("{}_API_KEY", name.to_ascii_uppercase()));
                (base_url, api_key_env)
            }
        };

        let api_key = match crate::providers::resolve_credential_for_endpoint(
            name,
            &api_key_env,
            endpoint.api_key.as_ref(),
            credentials,
        ) {
            Ok(key) => key,
            Err(error) => {
                failures.push(SourceFailure {
                    provider: name.to_string(),
                    reason: error.to_string(),
                });
                continue;
            }
        };
        let source =
            match source_for_classified(client.clone(), kind, name, base_url, Some(api_key)) {
                Ok(source) => source,
                Err(error) => {
                    failures.push(SourceFailure {
                        provider: name.into(),
                        reason: error.to_string(),
                    });
                    continue;
                }
            };
        sources.push(ConfiguredSource {
            source: Arc::from(source),
            metadata_provider: provider_mapping(name, endpoint.metadata_provider.as_deref()),
        });
    }

    if let Some(requested) = requested
        && !saw_requested
    {
        failures.push(SourceFailure {
            provider: requested.to_string(),
            reason: "provider is not configured".to_string(),
        });
    }
    (sources, failures)
}

/// What a provider will say about a credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialCheck {
    Valid,
    Rejected,
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ModelSourceError {
    #[error("invalid {provider} discovery configuration: {reason}")]
    InvalidConfiguration {
        provider: String,
        reason: &'static str,
    },
    #[error("could not reach the {provider} model catalog ({kind})")]
    Transport {
        provider: String,
        kind: &'static str,
    },
    #[error("the {provider} model catalog answered HTTP {status}")]
    Status { provider: String, status: u16 },
    #[error("the {provider} model catalog does not support discovery")]
    Unsupported { provider: String },
    #[error("could not decode the {provider} model catalog")]
    Decode { provider: String },
    #[error("the {provider} model catalog returned an invalid response envelope")]
    InvalidEnvelope { provider: String },
    #[error("the {provider} model catalog has an invalid endpoint")]
    InvalidEndpoint { provider: String },
    #[error("the {provider} model catalog response was paginated but had no usable next page")]
    Pagination { provider: String },
}

/// Read a catalog body under [`crate::providers::limits::CATALOG_BYTES`].
///
/// `Response::json` buffers whatever arrives; a catalog is a whole document
/// from an endpoint the user configured, and a malfunctioning one must not be
/// able to exhaust memory before a timeout notices.
pub(super) async fn bounded_catalog_json(
    provider: &str,
    response: reqwest::Response,
) -> Result<serde_json::Value, ModelSourceError> {
    let body =
        crate::providers::openai::bounded_body(response, crate::providers::limits::CATALOG_BYTES)
            .await
            .map_err(|error| transport_error(provider, &error))?;
    serde_json::from_str(&body).map_err(|_| ModelSourceError::Decode {
        provider: provider.to_string(),
    })
}

pub(super) fn transport_error(provider: &str, error: &reqwest::Error) -> ModelSourceError {
    // Do not render the reqwest error: its nested URL can contain credentials
    // when a user configured an endpoint with query authentication.
    let kind = if error.is_timeout() {
        "timeout"
    } else if error.is_decode() {
        "decode failure"
    } else {
        "network failure"
    };
    ModelSourceError::Transport {
        provider: provider.to_string(),
        kind,
    }
}

/// OpenAI-compatible `/models` adapter for custom endpoints.
pub(super) struct CompatibleSource {
    client: reqwest::Client,
    provider: String,
    base_url: String,
    api_key: Option<SecretString>,
}

/// Wire shape for the compatible adapter. It stays in this adapter module so
/// OpenRouter's richer native catalog cannot accidentally become the generic
/// contract for every endpoint.
#[derive(serde::Deserialize, Debug, Default)]
#[serde(default)]
struct CompatibleCatalogEntry {
    id: String,
    name: String,
    context_length: Option<u32>,
    top_provider: Option<CompatibleTopProvider>,
    supported_parameters: Option<Vec<String>>,
    architecture: CompatibleArchitecture,
}

#[derive(serde::Deserialize, Debug, Default)]
#[serde(default)]
struct CompatibleArchitecture {
    input_modalities: Vec<String>,
}

#[derive(serde::Deserialize, Debug, Default)]
#[serde(default)]
struct CompatibleTopProvider {
    context_length: Option<u32>,
    max_completion_tokens: Option<u32>,
}

impl fmt::Debug for CompatibleSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CompatibleSource")
            .field("provider", &self.provider)
            .finish_non_exhaustive()
    }
}

impl CompatibleSource {
    pub(super) fn new(
        client: reqwest::Client,
        provider: impl Into<String>,
        base_url: impl Into<String>,
        api_key: Option<SecretString>,
    ) -> Self {
        Self {
            client,
            provider: provider.into(),
            base_url: base_url.into(),
            api_key,
        }
    }
}

#[async_trait]
impl ModelSource for CompatibleSource {
    fn provider(&self) -> &str {
        &self.provider
    }

    async fn discover(&self) -> Result<DiscoveryResult, ModelSourceError> {
        discover_openai_compatible(
            &self.client,
            &self.provider,
            &self.base_url,
            self.api_key.as_ref(),
        )
        .await
    }
}

pub(super) async fn discover_openai_compatible(
    client: &reqwest::Client,
    provider: &str,
    base_url: &str,
    api_key: Option<&SecretString>,
) -> Result<DiscoveryResult, ModelSourceError> {
    let mut url =
        reqwest::Url::parse(&crate::providers::openai::models_url(base_url)).map_err(|_| {
            ModelSourceError::InvalidEndpoint {
                provider: provider.to_string(),
            }
        })?;
    let mut seen_cursors = BTreeSet::new();
    let mut combined = DiscoveryResult::complete(Vec::new());

    loop {
        let mut request = client.get(url.clone());
        if let Some(key) = api_key {
            request = request.bearer_auth(key.expose());
        }
        let response = request
            .send()
            .await
            .map_err(|error| transport_error(provider, &error))?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND
            || status == reqwest::StatusCode::METHOD_NOT_ALLOWED
        {
            return Err(ModelSourceError::Unsupported {
                provider: provider.to_string(),
            });
        }
        if !status.is_success() {
            return Err(ModelSourceError::Status {
                provider: provider.to_string(),
                status: status.as_u16(),
            });
        }
        let value = bounded_catalog_json(provider, response).await?;
        let (page, cursor) = parse_openai_page(provider, value)?;
        combined.entries.extend(page.entries);
        combined.issues.extend(page.issues);
        if !page.enumeration.is_complete() {
            combined.enumeration = EnumerationStatus::Incomplete;
        }
        let Some(cursor) = cursor else {
            return Ok(combined);
        };
        if !seen_cursors.insert(cursor.clone()) {
            return Err(ModelSourceError::Pagination {
                provider: provider.to_string(),
            });
        }
        url.query_pairs_mut().append_pair("after", &cursor);
    }
}

fn parse_openai_page(
    provider: &str,
    value: serde_json::Value,
) -> Result<(DiscoveryResult, Option<String>), ModelSourceError> {
    let Some(data) = value.get("data").and_then(serde_json::Value::as_array) else {
        return Err(ModelSourceError::InvalidEnvelope {
            provider: provider.to_string(),
        });
    };
    let mut entries = Vec::new();
    let mut issues = Vec::new();
    for item in data {
        let Some(id) = item.get("id").and_then(serde_json::Value::as_str) else {
            issues.push(DiscoveryIssue {
                model: None,
                reason: "entry has no string id".to_string(),
            });
            continue;
        };
        let Some(id) = UpstreamModelId::new(id) else {
            issues.push(DiscoveryIssue {
                model: Some(id.to_string()),
                reason: "entry id is empty".to_string(),
            });
            continue;
        };
        let entry = match serde_json::from_value::<CompatibleCatalogEntry>(item.clone()) {
            Ok(entry) => entry,
            Err(_) => {
                issues.push(DiscoveryIssue {
                    model: Some(id.as_str().to_string()),
                    reason: "entry has invalid fields".to_string(),
                });
                continue;
            }
        };
        entries.push(DiscoveredModel {
            id,
            facts: compatible_facts(&entry),
        });
    }
    let result = if issues.is_empty() {
        DiscoveryResult::complete(entries)
    } else {
        DiscoveryResult::incomplete(entries, issues)
    };
    let cursor = if value.get("has_more").and_then(serde_json::Value::as_bool) == Some(true) {
        let Some(cursor) = value.get("last_id").and_then(serde_json::Value::as_str) else {
            return Err(ModelSourceError::Pagination {
                provider: provider.to_string(),
            });
        };
        let Some(cursor) = UpstreamModelId::new(cursor) else {
            return Err(ModelSourceError::Pagination {
                provider: provider.to_string(),
            });
        };
        Some(cursor.as_str().to_string())
    } else {
        None
    };
    Ok((result, cursor))
}

fn compatible_facts(entry: &CompatibleCatalogEntry) -> CachedModel {
    let supports = |name: &str| {
        entry
            .supported_parameters
            .as_ref()
            .is_some_and(|parameters| parameters.iter().any(|parameter| parameter == name))
    };
    let tool_support =
        entry
            .supported_parameters
            .as_ref()
            .map_or(CapabilityEvidence::Unknown, |parameters| {
                if parameters.iter().any(|parameter| parameter == "tools") {
                    CapabilityEvidence::Supported
                } else {
                    CapabilityEvidence::Unsupported
                }
            });
    let reasoning_style = if supports("reasoning") {
        ReasoningStyle::Nested
    } else if supports("reasoning_effort") {
        ReasoningStyle::Flat
    } else {
        ReasoningStyle::None
    };
    let mut capabilities = Vec::new();
    if tool_support == CapabilityEvidence::Supported {
        capabilities.push(ModelCapability::ToolUse);
    }
    for modality in &entry.architecture.input_modalities {
        match modality.as_str() {
            "image" => capabilities.push(ModelCapability::ImageIn),
            "video" => capabilities.push(ModelCapability::VideoIn),
            "audio" => capabilities.push(ModelCapability::AudioIn),
            _ => {}
        }
    }
    if reasoning_style != ReasoningStyle::None {
        capabilities.push(ModelCapability::Thinking);
    }
    CachedModel {
        display_name: (!entry.name.is_empty()).then(|| entry.name.clone()),
        max_context_size: entry
            .top_provider
            .as_ref()
            .and_then(|provider| provider.context_length)
            .or(entry.context_length),
        max_output_size: entry
            .top_provider
            .as_ref()
            .and_then(|provider| provider.max_completion_tokens),
        capabilities,
        support_efforts: Vec::new(),
        reasoning_style,
        tool_support,
        ..CachedModel::default()
    }
}

/// What a sync changed, so each frontend can report a useful compact result.
///
/// The changed models are named, not counted. A count can only ever become a
/// sentence — "3 added" is not something the reader can act on — while the ids
/// let a picker mark the rows the refresh actually produced. Counts remain
/// available as `.len()`, so there is one source of truth rather than a count
/// and a set that can disagree.
///
/// Ids are *selectable* ids (`provider/model`), the namespace every consumer
/// already selects models by. Emitting the bare upstream id here would push
/// the prefixing rule out to each frontend.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SyncSummary {
    pub added: BTreeSet<String>,
    pub updated: BTreeSet<String>,
    pub removed: BTreeSet<String>,
    pub unchanged: usize,
    pub rejected: usize,
    pub complete: bool,
}

impl SyncSummary {
    pub fn total(&self) -> usize {
        self.added.len() + self.updated.len() + self.unchanged
    }

    /// Whether this sync has anything to report. A refresh that confirmed the
    /// catalog is unchanged is the common case, and saying so costs a line
    /// that never varies.
    pub fn is_noop(&self) -> bool {
        self.added.is_empty()
            && self.updated.is_empty()
            && self.removed.is_empty()
            && self.rejected == 0
    }
}

/// Merge one provider's prepared discovery result. Incomplete enumeration can
/// add/update facts but cannot authorize removals.
pub fn apply_discovery(
    file: &mut ModelsFile,
    provider: &str,
    result: &DiscoveryResult,
) -> SyncSummary {
    let previous = file.providers.get(provider).cloned().unwrap_or_default();
    let mut next = previous.clone();
    let mut summary = SyncSummary {
        rejected: result.issues.len(),
        complete: result.enumeration.is_complete(),
        ..SyncSummary::default()
    };
    for entry in &result.entries {
        let id = entry.id.as_str();
        match previous.get(id) {
            Some(old) if *old == entry.facts => summary.unchanged += 1,
            Some(_) => {
                summary
                    .updated
                    .insert(ModelsFile::selectable_id(provider, id));
            }
            None => {
                summary
                    .added
                    .insert(ModelsFile::selectable_id(provider, id));
            }
        }
        next.insert(id.to_string(), entry.facts.clone());
    }
    if result.enumeration.is_complete() {
        next.retain(|id, _| result.entries.iter().any(|entry| entry.id.as_str() == id));
        summary.removed = previous
            .keys()
            .filter(|id| !next.contains_key(*id))
            .map(|id| ModelsFile::selectable_id(provider, id))
            .collect();
    }
    file.providers.insert(provider.to_string(), next);
    let now = cache::now_unix();
    file.provider_checked_at.insert(provider.to_string(), now);
    file.fetched_at = Some(now);
    summary
}

/// Compatibility helper for older callers that already have normalized
/// complete entries.
pub fn apply_sync(
    file: &mut ModelsFile,
    provider: &str,
    fetched: Vec<(String, CachedModel)>,
) -> SyncSummary {
    let entries = fetched
        .into_iter()
        .filter_map(|(id, facts)| UpstreamModelId::new(id).map(|id| DiscoveredModel { id, facts }))
        .collect();
    apply_discovery(file, provider, &DiscoveryResult::complete(entries))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ReasoningStyle;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn model(context: u32) -> CachedModel {
        CachedModel {
            max_context_size: Some(context),
            reasoning_style: ReasoningStyle::Nested,
            tool_support: CapabilityEvidence::Supported,
            ..CachedModel::default()
        }
    }

    #[test]
    fn sync_reports_each_kind_of_change() {
        let mut file = ModelsFile::default();
        apply_sync(
            &mut file,
            "openrouter",
            vec![("a".into(), model(1)), ("b".into(), model(2))],
        );

        let summary = apply_sync(
            &mut file,
            "openrouter",
            vec![
                ("a".into(), model(1)),
                ("b".into(), model(99)),
                ("c".into(), model(3)),
            ],
        );

        assert_eq!(
            summary,
            SyncSummary {
                added: BTreeSet::from(["openrouter/c".to_string()]),
                updated: BTreeSet::from(["openrouter/b".to_string()]),
                removed: BTreeSet::new(),
                unchanged: 1,
                rejected: 0,
                complete: true,
            }
        );
    }

    #[test]
    fn complete_discovery_reports_removed_rows() {
        let mut cache = ModelsFile::default();
        apply_sync(&mut cache, "custom", vec![("old".into(), model(1))]);
        let report = apply_sync(&mut cache, "custom", vec![("new".into(), model(2))]);
        assert_eq!(report.removed, BTreeSet::from(["custom/old".to_string()]));
        assert_eq!(report.added, BTreeSet::from(["custom/new".to_string()]));
        assert!(!cache.providers["custom"].contains_key("old"));
    }

    #[test]
    fn incomplete_discovery_retains_unverified_models() {
        let mut file = ModelsFile::default();
        apply_sync(&mut file, "openrouter", vec![("gone".into(), model(1))]);
        let result = DiscoveryResult::incomplete(
            vec![DiscoveredModel {
                id: UpstreamModelId::new("kept").expect("id"),
                facts: model(2),
            }],
            vec![DiscoveryIssue {
                model: None,
                reason: "invalid sibling".to_string(),
            }],
        );

        let summary = apply_discovery(&mut file, "openrouter", &result);

        assert_eq!(summary.rejected, 1);
        assert!(file.providers["openrouter"].contains_key("gone"));
        assert!(file.providers["openrouter"].contains_key("kept"));
    }

    #[test]
    fn sync_leaves_other_providers_alone() {
        let mut file = ModelsFile::default();
        apply_sync(&mut file, "lmstudio", vec![("local".into(), model(1))]);
        apply_sync(&mut file, "openrouter", vec![("remote".into(), model(2))]);
        assert!(file.providers["lmstudio"].contains_key("local"));
    }

    #[test]
    fn source_debug_and_provider_errors_do_not_expose_credentials_or_urls() {
        let source = source_for(
            reqwest::Client::new(),
            "custom",
            "https://user:secret@example.invalid/v1?api_key=secret",
            Some(SecretString::from("stored-secret")),
        )
        .unwrap();
        let debug = format!("{source:?}");
        assert!(!debug.contains("secret"), "{debug}");
        assert!(!debug.contains("example.invalid"), "{debug}");

        let error = ModelSourceError::Transport {
            provider: "custom".to_string(),
            kind: "network failure",
        };
        assert!(!error.to_string().contains("secret"));
        assert!(!error.to_string().contains("example.invalid"));
    }

    #[tokio::test]
    async fn compatible_discovery_follows_openai_pagination() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(query_param("after", "page-one"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "page-two"}],
                "has_more": false
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "page-one"}],
                "has_more": true,
                "last_id": "page-one"
            })))
            .mount(&server)
            .await;

        let source = CompatibleSource::new(
            reqwest::Client::new(),
            "custom",
            format!("{}/v1", server.uri()),
            None,
        );
        let result = source.discover().await.expect("paginated catalog");

        assert_eq!(
            result
                .entries
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            vec!["page-one", "page-two"]
        );
    }

    #[tokio::test]
    async fn compatible_discovery_rejects_bad_envelopes_and_keeps_valid_siblings() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [
                    {"id": "valid"},
                    {"id": 12},
                    {"id": "bad-fields", "name": 12}
                ]
            })))
            .mount(&server)
            .await;
        let source = CompatibleSource::new(
            reqwest::Client::new(),
            "custom",
            format!("{}/v1", server.uri()),
            None,
        );
        let result = source.discover().await.expect("valid siblings");
        assert_eq!(result.entries.len(), 1);
        assert_eq!(result.issues.len(), 2);
        assert!(!result.enumeration.is_complete());

        let malformed_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "models": []
            })))
            .mount(&malformed_server)
            .await;
        let malformed = CompatibleSource::new(
            reqwest::Client::new(),
            "custom",
            format!("{}/v1", malformed_server.uri()),
            None,
        );
        assert!(matches!(
            malformed.discover().await,
            Err(ModelSourceError::InvalidEnvelope { .. })
        ));
    }

    #[tokio::test]
    async fn compatible_discovery_reports_unsupported_and_authentication_statuses() {
        for (status, expected) in [
            (
                404,
                ModelSourceError::Unsupported {
                    provider: "custom".to_string(),
                },
            ),
            (
                401,
                ModelSourceError::Status {
                    provider: "custom".to_string(),
                    status: 401,
                },
            ),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/v1/models"))
                .respond_with(ResponseTemplate::new(status))
                .mount(&server)
                .await;
            let source = CompatibleSource::new(
                reqwest::Client::new(),
                "custom",
                format!("{}/v1", server.uri()),
                None,
            );
            assert_eq!(source.discover().await.expect_err("status"), expected);
        }
    }
}
