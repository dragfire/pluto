//! OpenRouter's native model catalog adapter.
//!
//! The native response is useful because it carries routed context limits and
//! the provider's actual request-parameter evidence. It is still only an
//! availability check: optional metadata enrichment is handled by the
//! provider-neutral models.dev adapter.

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;
use std::fmt;

use super::{
    CachedModel, CredentialCheck, DiscoveredModel, DiscoveryIssue, DiscoveryResult, ModelSource,
    ModelSourceError, UpstreamModelId,
};
use crate::config::{CapabilityEvidence, ModelCapability, ReasoningStyle};
use crate::credentials::SecretString;

const PARAM_TOOLS: &str = "tools";
const PARAM_REASONING: &str = "reasoning";
const PARAM_REASONING_EFFORT: &str = "reasoning_effort";
const PARAM_INCLUDE_REASONING: &str = "include_reasoning";

#[derive(Deserialize, Debug, Default)]
#[serde(default)]
struct OpenRouterCatalogEntry {
    id: String,
    name: String,
    context_length: Option<u32>,
    top_provider: Option<OpenRouterTopProvider>,
    supported_parameters: Option<Vec<String>>,
    architecture: OpenRouterArchitecture,
}

#[derive(Deserialize, Debug, Default)]
#[serde(default)]
struct OpenRouterArchitecture {
    input_modalities: Vec<String>,
}

#[derive(Deserialize, Debug, Default)]
#[serde(default)]
struct OpenRouterTopProvider {
    context_length: Option<u32>,
    max_completion_tokens: Option<u32>,
}

/// Reads `GET {base_url}/models` from an OpenRouter-shaped endpoint.
pub struct OpenRouterSource {
    client: reqwest::Client,
    provider: String,
    base_url: String,
    api_key: Option<SecretString>,
}

impl fmt::Debug for OpenRouterSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OpenRouterSource")
            .field("provider", &self.provider)
            .finish_non_exhaustive()
    }
}

impl OpenRouterSource {
    pub fn new(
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

    fn catalog_url(&self) -> String {
        crate::providers::openai::models_url(&self.base_url)
    }

    fn key_url(&self) -> String {
        let catalog = self.catalog_url();
        format!("{}/key", catalog.trim_end_matches("/models"))
    }
}

#[async_trait]
impl ModelSource for OpenRouterSource {
    fn provider(&self) -> &str {
        &self.provider
    }

    async fn discover(&self) -> Result<DiscoveryResult, ModelSourceError> {
        let mut request = self.client.get(self.catalog_url());
        // OpenRouter normally permits an unauthenticated catalog request, but
        // proxies with the same response shape may require the configured key.
        if let Some(key) = &self.api_key {
            request = request.bearer_auth(key.expose());
        }
        let response = request
            .send()
            .await
            .map_err(|error| super::transport_error(&self.provider, &error))?;
        let status = response.status();
        if !status.is_success() {
            return Err(ModelSourceError::Status {
                provider: self.provider.clone(),
                status: status.as_u16(),
            });
        }
        let value = response
            .json::<Value>()
            .await
            .map_err(|error| super::transport_error(&self.provider, &error))?;
        parse_catalog(&self.provider, value)
    }

    async fn verify_credential(&self) -> Result<CredentialCheck, ModelSourceError> {
        if self.provider != "openrouter" {
            return Ok(CredentialCheck::Unsupported);
        }
        let Some(key) = &self.api_key else {
            return Ok(CredentialCheck::Unsupported);
        };
        let response = self
            .client
            .get(self.key_url())
            .bearer_auth(key.expose())
            .send()
            .await
            .map_err(|error| super::transport_error(&self.provider, &error))?;
        match response.status() {
            status if status.is_success() => Ok(CredentialCheck::Valid),
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
                Ok(CredentialCheck::Rejected)
            }
            _ => Ok(CredentialCheck::Unsupported),
        }
    }
}

fn parse_catalog(provider: &str, value: Value) -> Result<DiscoveryResult, ModelSourceError> {
    let Some(data) = value.get("data").and_then(Value::as_array) else {
        return Err(ModelSourceError::InvalidEnvelope {
            provider: provider.to_string(),
        });
    };

    let mut entries = Vec::new();
    let mut issues = Vec::new();
    for item in data {
        let entry = match serde_json::from_value::<OpenRouterCatalogEntry>(item.clone()) {
            Ok(entry) => entry,
            Err(_) => {
                issues.push(DiscoveryIssue {
                    model: item.get("id").and_then(Value::as_str).map(str::to_string),
                    reason: "entry has invalid fields".to_string(),
                });
                continue;
            }
        };
        if entry.id.trim().is_empty() {
            issues.push(DiscoveryIssue {
                model: None,
                reason: "entry has no non-empty string id".to_string(),
            });
            continue;
        }
        let Some(id) = UpstreamModelId::new(entry.id.clone()) else {
            issues.push(DiscoveryIssue {
                model: None,
                reason: "entry id is empty".to_string(),
            });
            continue;
        };
        entries.push(DiscoveredModel {
            id,
            facts: derive(&entry),
        });
    }
    if issues.is_empty() {
        Ok(DiscoveryResult::complete(entries))
    } else {
        Ok(DiscoveryResult::incomplete(entries, issues))
    }
}

/// Convert one valid native entry without filtering it out. A model with
/// explicit incompatible or missing tool support remains in the cache so the
/// picker can explain its status and a user can add an explicit override.
fn derive(entry: &OpenRouterCatalogEntry) -> CachedModel {
    let supports = |parameter: &str| {
        entry
            .supported_parameters
            .as_ref()
            .is_some_and(|parameters| parameters.iter().any(|name| name == parameter))
    };
    let tool_support =
        entry
            .supported_parameters
            .as_ref()
            .map_or(CapabilityEvidence::Unknown, |parameters| {
                if parameters.iter().any(|name| name == PARAM_TOOLS) {
                    CapabilityEvidence::Supported
                } else {
                    CapabilityEvidence::Unsupported
                }
            });
    let reasoning_style = if supports(PARAM_REASONING) {
        ReasoningStyle::Nested
    } else if supports(PARAM_REASONING_EFFORT) {
        ReasoningStyle::Flat
    } else {
        ReasoningStyle::None
    };

    let mut capabilities = Vec::new();
    if tool_support == CapabilityEvidence::Supported {
        capabilities.push(ModelCapability::ToolUse);
    }
    match reasoning_style {
        ReasoningStyle::Nested | ReasoningStyle::Flat => {
            capabilities.push(ModelCapability::Thinking)
        }
        ReasoningStyle::None if supports(PARAM_INCLUDE_REASONING) => {
            capabilities.push(ModelCapability::AlwaysThinking)
        }
        ReasoningStyle::None => {}
    }
    for modality in &entry.architecture.input_modalities {
        match modality.as_str() {
            "image" => capabilities.push(ModelCapability::ImageIn),
            "video" => capabilities.push(ModelCapability::VideoIn),
            "audio" => capabilities.push(ModelCapability::AudioIn),
            _ => {}
        }
    }

    let top_provider = entry.top_provider.as_ref();
    CachedModel {
        display_name: (!entry.name.is_empty()).then(|| entry.name.clone()),
        max_context_size: top_provider
            .and_then(|provider| provider.context_length)
            .or(entry.context_length),
        max_output_size: top_provider.and_then(|provider| provider.max_completion_tokens),
        capabilities,
        support_efforts: Vec::new(),
        reasoning_style,
        tool_support,
        ..CachedModel::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Deserialize, Debug, Default)]
    #[serde(default)]
    struct FixtureCatalog {
        data: Vec<OpenRouterCatalogEntry>,
    }

    const FIXTURE: &str = include_str!("../../tests/fixtures/openrouter_models.json");

    fn derived() -> std::collections::BTreeMap<String, CachedModel> {
        let catalog: FixtureCatalog = serde_json::from_str(FIXTURE).expect("fixture parses");
        catalog
            .data
            .iter()
            .map(|entry| (entry.id.clone(), derive(entry)))
            .collect()
    }

    #[test]
    fn models_without_tool_support_remain_with_negative_evidence() {
        let models = derived();
        assert_eq!(
            models["google/gemini-3.1-flash-image"].tool_support,
            CapabilityEvidence::Unsupported
        );
        assert!(models.contains_key("anthropic/claude-sonnet-4.5"));
    }

    #[test]
    fn missing_tool_support_is_unknown() {
        let entry: OpenRouterCatalogEntry = serde_json::from_value(serde_json::json!({
            "id": "unknown",
            "name": "Unknown"
        }))
        .expect("entry");
        assert_eq!(derive(&entry).tool_support, CapabilityEvidence::Unknown);
    }

    #[test]
    fn the_reasoning_parameter_selects_the_nested_spelling() {
        let models = derived();
        assert_eq!(
            models["anthropic/claude-sonnet-4.5"].reasoning_style,
            ReasoningStyle::Nested
        );
        assert!(
            models["anthropic/claude-sonnet-4.5"]
                .capabilities
                .contains(&ModelCapability::Thinking)
        );
    }

    #[test]
    fn nested_wins_when_both_reasoning_spellings_are_present() {
        let catalog: FixtureCatalog = serde_json::from_str(FIXTURE).expect("fixture parses");
        let entry = catalog
            .data
            .iter()
            .find(|entry| entry.id == "z-ai/glm-5.2")
            .expect("fixture entry");
        assert!(
            entry
                .supported_parameters
                .as_ref()
                .expect("parameters")
                .iter()
                .any(|name| name == PARAM_REASONING_EFFORT)
        );
        assert_eq!(
            derived()["z-ai/glm-5.2"].reasoning_style,
            ReasoningStyle::Nested
        );
    }

    #[test]
    fn reasoning_flag_does_not_guess_effort_values() {
        let model = &derived()["anthropic/claude-sonnet-4.5"];
        assert!(model.support_efforts.is_empty());
    }

    #[test]
    fn input_modalities_become_capabilities() {
        let models = derived();
        assert!(
            models["anthropic/claude-sonnet-4.5"]
                .capabilities
                .contains(&ModelCapability::ImageIn)
        );
        assert!(
            models["bytedance-seed/seed-2-1-turbo"]
                .capabilities
                .contains(&ModelCapability::VideoIn)
        );
    }

    #[test]
    fn routed_context_length_wins() {
        let models = derived();
        assert_eq!(
            models["deepseek/deepseek-r1"].max_context_size,
            Some(64_000)
        );
        assert_eq!(models["deepseek/deepseek-r1"].max_output_size, Some(16_000));
    }

    #[test]
    fn missing_output_limit_is_not_an_error() {
        let models = derived();
        assert_eq!(models["z-ai/glm-5.2"].max_output_size, None);
        assert_eq!(models["z-ai/glm-5.2"].max_context_size, Some(262_144));
    }

    #[test]
    fn display_name_comes_from_catalog() {
        assert_eq!(
            derived()["anthropic/claude-sonnet-4.5"]
                .display_name
                .as_deref(),
            Some("Anthropic: Claude Sonnet 4.5")
        );
    }

    #[test]
    fn catalog_url_is_found_from_either_base_url_form() {
        let url = |base: &str| {
            OpenRouterSource::new(reqwest::Client::new(), "openrouter", base, None).catalog_url()
        };
        assert_eq!(
            url("https://openrouter.ai/api/v1/"),
            "https://openrouter.ai/api/v1/models"
        );
        assert_eq!(
            url("https://openrouter.ai/api/v1/chat/completions"),
            "https://openrouter.ai/api/v1/models"
        );
    }

    #[test]
    fn key_url_resolves_the_same_root_as_catalog() {
        let url = |base: &str| {
            OpenRouterSource::new(reqwest::Client::new(), "openrouter", base, None).key_url()
        };
        assert_eq!(
            url("https://openrouter.ai/api/v1"),
            "https://openrouter.ai/api/v1/key"
        );
        assert_eq!(
            url("https://openrouter.ai/api/v1/chat/completions"),
            "https://openrouter.ai/api/v1/key"
        );
    }

    #[tokio::test]
    async fn no_credential_is_unsupported_rather_than_valid() {
        let source = OpenRouterSource::new(
            reqwest::Client::new(),
            "openrouter",
            "https://openrouter.ai/api/v1",
            None,
        );
        assert_eq!(
            source.verify_credential().await.unwrap(),
            CredentialCheck::Unsupported
        );
    }

    #[tokio::test]
    async fn non_openrouter_sources_do_not_probe_key_endpoint() {
        let source = OpenRouterSource::new(
            reqwest::Client::new(),
            "opencode",
            "http://127.0.0.1:1/v1",
            Some(SecretString::from("a-key")),
        );
        assert_eq!(
            source.verify_credential().await.unwrap(),
            CredentialCheck::Unsupported
        );
    }
}
