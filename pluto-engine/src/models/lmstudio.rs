//! LM Studio discovery adapter.
//!
//! The compatible `/v1/models` response establishes which ids can be served.
//! LM Studio's native `/api/v1/models` response is an optional second source of
//! facts for those exact ids; failure to read it never throws away a valid
//! compatible enumeration.

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;
use std::fmt;

use super::{
    CachedModel, CompatibleSource, CredentialCheck, DiscoveryIssue, DiscoveryResult, ModelSource,
    ModelSourceError,
};
use crate::config::{CapabilityEvidence, ModelCapability, ReasoningEffort, ReasoningStyle};
use crate::credentials::SecretString;

pub struct LmStudioSource {
    compatible: CompatibleSource,
    client: reqwest::Client,
    provider: String,
    base_url: String,
    api_key: Option<SecretString>,
}

impl fmt::Debug for LmStudioSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LmStudioSource")
            .field("provider", &self.provider)
            .finish_non_exhaustive()
    }
}

impl LmStudioSource {
    pub fn new(
        client: reqwest::Client,
        provider: impl Into<String>,
        base_url: impl Into<String>,
        api_key: Option<SecretString>,
    ) -> Self {
        let provider = provider.into();
        let base_url = base_url.into();
        Self {
            compatible: CompatibleSource::new(
                client.clone(),
                provider.clone(),
                base_url.clone(),
                api_key.clone(),
            ),
            client,
            provider,
            base_url,
            api_key,
        }
    }

    fn native_url(&self) -> Result<reqwest::Url, ModelSourceError> {
        let mut url =
            reqwest::Url::parse(&self.base_url).map_err(|_| ModelSourceError::InvalidEndpoint {
                provider: self.provider.clone(),
            })?;
        url.set_path("/api/v1/models");
        url.set_query(None);
        url.set_fragment(None);
        Ok(url)
    }
}

#[async_trait]
impl ModelSource for LmStudioSource {
    fn provider(&self) -> &str {
        &self.provider
    }

    fn allows_metadata_context_limit(&self) -> bool {
        false
    }

    async fn discover(&self) -> Result<DiscoveryResult, ModelSourceError> {
        let mut compatible = self.compatible.discover().await?;
        // The compatible endpoint may expose a theoretical context limit. It
        // does not establish what the currently loaded LM Studio instance can
        // accept, so only the native loaded-instance fact may populate this
        // field for a local provider.
        for entry in &mut compatible.entries {
            entry.facts.max_context_size = None;
        }
        let url = self.native_url()?;
        let mut request = self
            .client
            .get(url)
            .timeout(std::time::Duration::from_secs(5));
        if let Some(key) = &self.api_key {
            request = request.bearer_auth(key.expose());
        }
        let response = match request.send().await {
            Ok(response) => response,
            Err(error) => {
                return Ok(with_native_issue(
                    compatible,
                    format_native_error(&super::transport_error(&self.provider, &error)),
                ));
            }
        };
        let status = response.status();
        if !status.is_success() {
            return Ok(with_native_issue(
                compatible,
                if status == reqwest::StatusCode::NOT_FOUND
                    || status == reqwest::StatusCode::METHOD_NOT_ALLOWED
                {
                    "native metadata endpoint is unavailable".to_string()
                } else {
                    format!("native metadata endpoint answered HTTP {}", status.as_u16())
                },
            ));
        }
        let value = match response.json::<Value>().await {
            Ok(value) => value,
            Err(error) => {
                return Ok(with_native_issue(
                    compatible,
                    format_native_error(&super::transport_error(&self.provider, &error)),
                ));
            }
        };
        enrich_native(compatible, value)
    }

    async fn verify_credential(&self) -> Result<CredentialCheck, ModelSourceError> {
        Ok(CredentialCheck::Unsupported)
    }
}

fn format_native_error(error: &ModelSourceError) -> String {
    match error {
        ModelSourceError::Transport { kind, .. } => {
            format!("native metadata request failed ({kind})")
        }
        _ => "native metadata request failed".to_string(),
    }
}

fn with_native_issue(mut result: DiscoveryResult, reason: String) -> DiscoveryResult {
    result.issues.push(DiscoveryIssue {
        model: None,
        reason,
    });
    result
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct NativeModel {
    #[serde(rename = "type")]
    model_type: String,
    key: String,
    display_name: Option<String>,
    loaded_instances: Vec<LoadedInstance>,
    capabilities: NativeCapabilities,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct LoadedInstance {
    id: Option<String>,
    model_key: Option<String>,
    config: LoadedConfig,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct LoadedConfig {
    context_length: Option<u32>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct NativeCapabilities {
    vision: Option<bool>,
    trained_for_tool_use: Option<bool>,
    reasoning: Option<NativeReasoning>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct NativeReasoning {
    allowed_options: Vec<String>,
}

fn enrich_native(
    mut result: DiscoveryResult,
    value: Value,
) -> Result<DiscoveryResult, ModelSourceError> {
    let Some(models) = value.get("models") else {
        return Ok(with_native_issue(
            result,
            "native metadata response had no models array".to_string(),
        ));
    };
    let Some(models) = models.as_array() else {
        return Ok(with_native_issue(
            result,
            "native metadata response had an invalid models array".to_string(),
        ));
    };

    let mut native = std::collections::BTreeMap::new();
    for item in models {
        let parsed = match serde_json::from_value::<NativeModel>(item.clone()) {
            Ok(model) if model.model_type == "llm" && !model.key.trim().is_empty() => model,
            Ok(model) if model.model_type != "llm" => continue,
            Ok(_) => {
                result.issues.push(DiscoveryIssue {
                    model: None,
                    reason: "native model entry has no non-empty key".to_string(),
                });
                continue;
            }
            Err(_) => {
                result.issues.push(DiscoveryIssue {
                    model: None,
                    reason: "native model entry has invalid fields".to_string(),
                });
                continue;
            }
        };
        native.insert(parsed.key.clone(), parsed);
    }

    for entry in &mut result.entries {
        if let Some(model) = native.get(entry.id.as_str()) {
            merge_native(&mut entry.facts, model);
        }
    }
    if !result.issues.is_empty() {
        result.enumeration = super::EnumerationStatus::Incomplete;
    }
    Ok(result)
}

fn merge_native(facts: &mut CachedModel, native: &NativeModel) {
    if facts.display_name.is_none() {
        facts.display_name = native.display_name.clone();
    }
    // A theoretical maximum is not a runtime limit. Only a loaded instance
    // with an identifiable context is allowed to replace the compatible
    // catalog's value for the current LM Studio process.
    let loaded_context = native
        .loaded_instances
        .iter()
        .filter(|instance| {
            instance.id.as_deref() == Some(native.key.as_str())
                || instance.model_key.as_deref() == Some(native.key.as_str())
        })
        .find_map(|instance| instance.config.context_length);
    if loaded_context.is_some() {
        facts.max_context_size = loaded_context;
    }
    if let Some(supports_tools) = native.capabilities.trained_for_tool_use {
        facts.tool_support = if supports_tools {
            CapabilityEvidence::Supported
        } else {
            CapabilityEvidence::Unsupported
        };
        if supports_tools && !facts.capabilities.contains(&ModelCapability::ToolUse) {
            facts.capabilities.push(ModelCapability::ToolUse);
        }
    }
    if native.capabilities.vision == Some(true)
        && !facts.capabilities.contains(&ModelCapability::ImageIn)
    {
        facts.capabilities.push(ModelCapability::ImageIn);
    }
    // Native reasoning options are model evidence only. The compatible
    // endpoint must also have identified the request parameter and wire shape
    // before these values can become picker controls.
    if facts.reasoning_style != ReasoningStyle::None
        && let Some(reasoning) = &native.capabilities.reasoning
    {
        let efforts = reasoning
            .allowed_options
            .iter()
            .filter_map(|option| match option.as_str() {
                "minimal" => Some(ReasoningEffort::Minimal),
                "low" => Some(ReasoningEffort::Low),
                "medium" => Some(ReasoningEffort::Medium),
                "high" => Some(ReasoningEffort::High),
                "xhigh" => Some(ReasoningEffort::Xhigh),
                "max" => Some(ReasoningEffort::Max),
                _ => None,
            })
            .collect::<Vec<_>>();
        if !efforts.is_empty() {
            facts.support_efforts = efforts;
            if !facts.capabilities.contains(&ModelCapability::Thinking) {
                facts.capabilities.push(ModelCapability::Thinking);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn native_metadata_enriches_exact_compatible_models() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{
                    "id": "local/model",
                    "context_length": 131072,
                    "supported_parameters": ["reasoning"]
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "models": [{
                    "type": "llm",
                    "key": "local/model",
                    "display_name": "Loaded model",
                    "capabilities": {
                        "vision": true,
                    "trained_for_tool_use": true,
                        "reasoning": {"allowed_options": ["low", "high"]}
                    },
                    "loaded_instances": [
                        {"id": "other/model", "config": {"context_length": 999}},
                        {"id": "local/model", "config": {"context_length": 4096}}
                    ]
                }]
            })))
            .mount(&server)
            .await;

        let source = LmStudioSource::new(
            reqwest::Client::new(),
            "lmstudio",
            format!("{}/v1", server.uri()),
            None,
        );
        let result = source.discover().await.expect("LM Studio discovery");
        let facts = &result.entries[0].facts;

        assert_eq!(facts.display_name.as_deref(), Some("Loaded model"));
        assert_eq!(facts.max_context_size, Some(4096));
        assert_eq!(facts.tool_support, CapabilityEvidence::Supported);
        assert!(facts.capabilities.contains(&ModelCapability::ImageIn));
        assert_eq!(
            facts.support_efforts,
            vec![ReasoningEffort::Low, ReasoningEffort::High]
        );
        assert!(result.enumeration.is_complete());
    }

    #[tokio::test]
    async fn native_metadata_does_not_use_another_instances_context() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "local/model", "context_length": 131072}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "models": [{
                    "type": "llm",
                    "key": "local/model",
                    "max_context_length": 131072,
                    "capabilities": {
                        "reasoning": {"allowed_options": ["low", "high"]}
                    },
                    "loaded_instances": [
                        {"id": "other/model", "config": {"context_length": 999}}
                    ]
                }]
            })))
            .mount(&server)
            .await;

        let source = LmStudioSource::new(
            reqwest::Client::new(),
            "lmstudio",
            format!("{}/v1", server.uri()),
            None,
        );
        let result = source.discover().await.expect("LM Studio discovery");

        assert_eq!(result.entries[0].facts.max_context_size, None);
        assert!(result.entries[0].facts.support_efforts.is_empty());
    }

    #[tokio::test]
    async fn unavailable_native_metadata_keeps_the_complete_compatible_list() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "local/model", "context_length": 131072}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/models"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let source = LmStudioSource::new(
            reqwest::Client::new(),
            "lmstudio",
            format!("{}/v1", server.uri()),
            None,
        );
        let result = source.discover().await.expect("LM Studio discovery");

        assert_eq!(result.entries.len(), 1);
        assert!(result.enumeration.is_complete());
        assert_eq!(result.issues.len(), 1);
        assert_eq!(result.entries[0].facts.max_context_size, None);
    }
}
