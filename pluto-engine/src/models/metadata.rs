//! Exact-match enrichment from models.dev.
//!
//! This adapter deliberately has no endpoint construction or credential
//! handling. Provider APIs establish availability; this catalog only fills
//! missing facts for a provider/model pair that the provider already listed.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use serde_json::Value;

use super::{CachedMetadata, CachedModel};
use crate::config::{CapabilityEvidence, ModelCapability, ReasoningEffort, ReasoningStyle};

pub const METADATA_URL: &str = "https://models.dev/api.json";
pub const METADATA_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// The provider id used by models.dev. This is an explicit mapping, never a
/// heuristic based on model names or endpoint URLs.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MetadataProvider(String);

impl MetadataProvider {
    pub fn new(value: impl Into<String>) -> Option<Self> {
        let value = value.into();
        (!value.trim().is_empty()).then_some(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for MetadataProvider {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MetadataResult {
    pub entries: BTreeMap<String, CachedMetadata>,
}

#[derive(Debug, thiserror::Error)]
pub enum MetadataError {
    #[error("could not reach the models.dev catalog ({kind})")]
    Transport { kind: &'static str },
    #[error("models.dev answered HTTP {status}")]
    Status { status: u16 },
    #[error("could not decode the models.dev catalog")]
    Decode,
    #[error("models.dev returned an invalid provider catalog")]
    InvalidEnvelope,
}

#[derive(Clone)]
pub struct MetadataAdapter {
    client: reqwest::Client,
    url: String,
}

impl fmt::Debug for MetadataAdapter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MetadataAdapter")
            .finish_non_exhaustive()
    }
}

impl MetadataAdapter {
    pub fn new(client: reqwest::Client) -> Self {
        Self {
            client,
            url: METADATA_URL.to_string(),
        }
    }

    pub fn with_url(client: reqwest::Client, url: impl Into<String>) -> Self {
        Self {
            client,
            url: url.into(),
        }
    }

    pub async fn fetch(&self) -> Result<MetadataResult, MetadataError> {
        let response = self.client.get(&self.url).send().await.map_err(|error| {
            let kind = if error.is_timeout() {
                "timeout"
            } else if error.is_decode() {
                "decode failure"
            } else {
                "network failure"
            };
            MetadataError::Transport { kind }
        })?;
        let status = response.status();
        if !status.is_success() {
            return Err(MetadataError::Status {
                status: status.as_u16(),
            });
        }
        // Bounded: a catalog document is read whole, and a malfunctioning
        // endpoint must not be able to make that unbounded.
        let body = crate::providers::openai::bounded_body(
            response,
            crate::providers::limits::CATALOG_BYTES,
        )
        .await
        .map_err(|_| MetadataError::Decode)?;
        let value = serde_json::from_str::<Value>(&body).map_err(|_| MetadataError::Decode)?;
        parse(value)
    }
}

/// Fill only fields absent from provider facts. `verified_style` comes from
/// the provider adapter, so a models.dev reasoning flag cannot by itself turn
/// into a request parameter or a set of selectable efforts.
pub fn enrich(provider: &str, model: &str, facts: &mut CachedModel, metadata: &CachedMetadata) {
    if facts.display_name.is_none() {
        facts.display_name = metadata.display_name.clone();
    }
    if facts.max_context_size.is_none() {
        facts.max_context_size = metadata.max_context_size;
    }
    if facts.max_output_size.is_none() {
        facts.max_output_size = metadata.max_output_size;
    }
    if facts.release_date.is_none() {
        facts.release_date = metadata.release_date.clone();
    }
    if facts.last_updated.is_none() {
        facts.last_updated = metadata.last_updated.clone();
    }
    for capability in &metadata.capabilities {
        if !facts.capabilities.contains(capability) {
            facts.capabilities.push(*capability);
        }
    }
    if facts.tool_support == CapabilityEvidence::Unknown
        && metadata.tool_support != CapabilityEvidence::Unknown
    {
        facts.tool_support = metadata.tool_support;
    }
    // models.dev's option list is only useful when this adapter has already
    // proved how to put the option on the wire. The provider/model key is in
    // the message for diagnostics in tests and future tracing, but it never
    // changes matching or mapping policy.
    if facts.reasoning_style != ReasoningStyle::None && facts.support_efforts.is_empty() {
        facts.support_efforts = metadata.support_efforts.clone();
        if !facts.support_efforts.is_empty()
            && !facts.capabilities.contains(&ModelCapability::Thinking)
        {
            facts.capabilities.push(ModelCapability::Thinking);
        }
    }
    let _ = (provider, model);
}

pub fn exact_key(provider: &MetadataProvider, model: &str) -> String {
    format!("{}/{}", provider.as_str(), model)
}

fn parse(value: Value) -> Result<MetadataResult, MetadataError> {
    let providers = value
        .get("providers")
        .and_then(Value::as_object)
        .or_else(|| value.as_object())
        .ok_or(MetadataError::InvalidEnvelope)?;
    let mut entries = BTreeMap::new();
    for (provider, raw_provider) in providers {
        let Some(models) = raw_provider.get("models").and_then(Value::as_object) else {
            // The top-level object may include version or generated-at fields.
            // Ignore those, but reject an object that looks like a provider and
            // has no model map only when it is explicitly under `providers`.
            continue;
        };
        for (model, raw_model) in models {
            if let Some(metadata) = parse_model(raw_model) {
                entries.insert(format!("{provider}/{model}"), metadata);
            }
        }
    }
    if entries.is_empty() && !providers.is_empty() {
        // An empty catalog is valid, but a map containing provider-shaped
        // values with malformed models is not useful enrichment data.
        let provider_shaped = providers
            .values()
            .any(|value| value.get("models").is_some());
        if provider_shaped {
            return Err(MetadataError::InvalidEnvelope);
        }
    }
    Ok(MetadataResult { entries })
}

fn parse_model(value: &Value) -> Option<CachedMetadata> {
    let object = value.as_object()?;
    let limit = object.get("limit").and_then(Value::as_object);
    let modalities = object.get("modalities").and_then(Value::as_object);
    let input_modalities = modalities
        .and_then(|modalities| modalities.get("input"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    let mut capabilities = Vec::new();
    for modality in input_modalities {
        match modality {
            "image" => capabilities.push(ModelCapability::ImageIn),
            "video" => capabilities.push(ModelCapability::VideoIn),
            "audio" => capabilities.push(ModelCapability::AudioIn),
            _ => {}
        }
    }
    let tool_support = object.get("tool_call").and_then(Value::as_bool).map_or(
        CapabilityEvidence::Unknown,
        |supported| {
            if supported {
                capabilities.push(ModelCapability::ToolUse);
                CapabilityEvidence::Supported
            } else {
                CapabilityEvidence::Unsupported
            }
        },
    );
    let support_efforts = object
        .get("reasoning_options")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|option| option.get("type").and_then(Value::as_str) == Some("effort"))
        .filter_map(|option| option.get("values").and_then(Value::as_array))
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(parse_effort)
        .collect::<Vec<_>>();
    if object.get("reasoning").and_then(Value::as_bool) == Some(true) {
        capabilities.push(ModelCapability::Thinking);
    }
    Some(CachedMetadata {
        display_name: object
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_string),
        max_context_size: limit
            .and_then(|limit| limit.get("context"))
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok()),
        max_output_size: limit
            .and_then(|limit| limit.get("output"))
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok()),
        capabilities,
        support_efforts,
        release_date: object
            .get("release_date")
            .and_then(Value::as_str)
            .map(str::to_string),
        last_updated: object
            .get("last_updated")
            .and_then(Value::as_str)
            .map(str::to_string),
        tool_support,
    })
}

fn parse_effort(value: &str) -> Option<ReasoningEffort> {
    match value {
        "minimal" => Some(ReasoningEffort::Minimal),
        "low" => Some(ReasoningEffort::Low),
        "medium" => Some(ReasoningEffort::Medium),
        "high" => Some(ReasoningEffort::High),
        "xhigh" => Some(ReasoningEffort::Xhigh),
        "max" => Some(ReasoningEffort::Max),
        _ => None,
    }
}

/// Built-in mappings are intentionally closed. Custom endpoints must provide
/// `metadata_provider` in their endpoint section.
pub fn provider_mapping(provider: &str, explicit: Option<&str>) -> Option<MetadataProvider> {
    explicit
        .and_then(MetadataProvider::new)
        .or_else(|| match provider {
            "openrouter" => MetadataProvider::new("openrouter"),
            "opencode" => MetadataProvider::new("opencode"),
            "opencode-go" => MetadataProvider::new("opencode-go"),
            "lmstudio" => MetadataProvider::new("lmstudio"),
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_provider_model_facts_and_exact_keys() {
        let value = serde_json::json!({
            "providers": {
                "openrouter": {
                    "models": {
                        "vendor/model": {
                            "name": "Vendor Model",
                            "limit": {"context": 1000, "output": 200},
                            "modalities": {"input": ["text", "image"]},
                            "tool_call": true,
                            "reasoning": true,
                            "reasoning_options": [{
                                "type": "effort",
                                "values": ["low", "high"]
                            }]
                        }
                    }
                }
            }
        });
        let result = parse(value).expect("metadata");
        let entry = &result.entries["openrouter/vendor/model"];
        assert_eq!(entry.max_context_size, Some(1000));
        assert_eq!(entry.tool_support, CapabilityEvidence::Supported);
        assert!(entry.capabilities.contains(&ModelCapability::ImageIn));
        assert_eq!(
            entry.support_efforts,
            vec![ReasoningEffort::Low, ReasoningEffort::High]
        );
    }

    #[test]
    fn reasoning_flag_alone_does_not_create_efforts() {
        let value = serde_json::json!({
            "providers": {"p": {"models": {"m": {"reasoning": true}}}}
        });
        let result = parse(value).expect("metadata");
        assert!(result.entries["p/m"].support_efforts.is_empty());
    }

    #[test]
    fn toggle_and_token_budget_reasoning_options_do_not_become_effort_values() {
        let value = serde_json::json!({
            "providers": {"p": {"models": {"m": {
                "reasoning": true,
                "reasoning_options": [
                    {"type": "toggle"},
                    {"type": "budget_tokens", "min": 0, "max": 1000}
                ]
            }}}}
        });
        let result = parse(value).expect("metadata");
        assert!(result.entries["p/m"].support_efforts.is_empty());
    }

    #[test]
    fn enrichment_is_field_by_field_and_preserves_explicit_false() {
        let mut facts = CachedModel {
            display_name: Some("Provider name".to_string()),
            tool_support: CapabilityEvidence::Unsupported,
            reasoning_style: ReasoningStyle::Flat,
            ..CachedModel::default()
        };
        let metadata = CachedMetadata {
            display_name: Some("Catalog name".to_string()),
            max_context_size: Some(10),
            tool_support: CapabilityEvidence::Supported,
            support_efforts: vec![ReasoningEffort::Low],
            ..CachedMetadata::default()
        };
        enrich("p", "m", &mut facts, &metadata);
        assert_eq!(facts.display_name.as_deref(), Some("Provider name"));
        assert_eq!(facts.tool_support, CapabilityEvidence::Unsupported);
        assert_eq!(facts.max_context_size, Some(10));
        assert_eq!(facts.support_efforts, vec![ReasoningEffort::Low]);
    }

    #[test]
    fn custom_provider_requires_explicit_mapping() {
        assert!(provider_mapping("custom", None).is_none());
        assert_eq!(
            provider_mapping("custom", Some("openai"))
                .expect("mapping")
                .as_str(),
            "openai"
        );
    }

    #[test]
    fn opencode_go_uses_its_own_metadata_mapping() {
        assert_eq!(
            provider_mapping("opencode-go", None)
                .expect("Go mapping")
                .as_str(),
            "opencode-go"
        );
        assert_eq!(
            provider_mapping("opencode", None)
                .expect("Zen mapping")
                .as_str(),
            "opencode"
        );
    }
}
