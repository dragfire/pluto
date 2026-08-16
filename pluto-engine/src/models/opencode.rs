//! OpenCode Zen's model catalog adapter.
//!
//! OpenCode exposes an OpenAI-shaped `/models` response, but unlike
//! OpenRouter it does not currently publish the `supported_parameters` field
//! that Pluto uses to prove tool support. The protocol-specific assumption
//! that a listed Zen model is agent-capable belongs here, rather than in the
//! shared OpenRouter parser or in the cache merge code.

use async_trait::async_trait;
use serde::Deserialize;

use super::{CachedModel, CredentialCheck, ModelSource, ModelSourceError};
use crate::config::ModelCapability;
use crate::credentials::SecretString;

/// Reads `GET {base_url}/models` from OpenCode Zen.
#[derive(Debug)]
pub struct OpenCodeSource {
    client: reqwest::Client,
    provider: String,
    base_url: String,
    api_key: Option<SecretString>,
}

impl OpenCodeSource {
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
}

#[async_trait]
impl ModelSource for OpenCodeSource {
    fn provider(&self) -> &str {
        &self.provider
    }

    async fn fetch(&self) -> Result<Vec<(String, CachedModel)>, ModelSourceError> {
        let mut request = self.client.get(self.catalog_url());
        if let Some(key) = &self.api_key {
            request = request.bearer_auth(key.expose());
        }
        let response = request
            .send()
            .await
            .map_err(|source| ModelSourceError::Transport {
                provider: self.provider.clone(),
                source,
            })?;
        let status = response.status();
        if !status.is_success() {
            return Err(ModelSourceError::Status {
                provider: self.provider.clone(),
                status: status.as_u16(),
            });
        }
        let catalog: ModelCatalog =
            response
                .json()
                .await
                .map_err(|source| ModelSourceError::Decode {
                    provider: self.provider.clone(),
                    source,
                })?;
        Ok(catalog.data.iter().filter_map(derive).collect())
    }

    async fn verify_credential(&self) -> Result<CredentialCheck, ModelSourceError> {
        // OpenCode has no provider-neutral credential-verification endpoint.
        // The catalog request is authenticated, so a rejected key is reported
        // by the sync rather than by pretending that `/key` exists here.
        Ok(CredentialCheck::Unsupported)
    }
}

#[derive(Deserialize, Debug, Default)]
#[serde(default)]
struct ModelCatalog {
    data: Vec<ModelEntry>,
}

#[derive(Deserialize, Debug, Default)]
#[serde(default)]
struct ModelEntry {
    id: String,
    name: Option<String>,
    context_length: Option<u32>,
    max_output_tokens: Option<u32>,
    max_completion_tokens: Option<u32>,
    /// Newer OpenAI-compatible catalogs may publish this field. When they do,
    /// honor an explicit lack of tools; current OpenCode responses omit it.
    supported_parameters: Option<Vec<String>>,
}

/// Convert one OpenCode entry into Pluto's provider-neutral cache shape.
fn derive(entry: &ModelEntry) -> Option<(String, CachedModel)> {
    if entry.id.is_empty()
        || entry
            .supported_parameters
            .as_ref()
            .is_some_and(|parameters| !parameters.iter().any(|name| name == "tools"))
    {
        return None;
    }

    Some((
        entry.id.clone(),
        CachedModel {
            display_name: entry.name.clone().filter(|name| !name.is_empty()),
            max_context_size: entry.context_length,
            max_output_size: entry.max_output_tokens.or(entry.max_completion_tokens),
            capabilities: vec![ModelCapability::ToolUse],
            supports_tools: true,
            ..CachedModel::default()
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn fetches_openai_shaped_opencode_models_without_tool_metadata() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "object": "list",
                "data": [
                    {
                        "id": "deepseek-v4-flash-free",
                        "object": "model",
                        "owned_by": "opencode"
                    }
                ]
            })))
            .mount(&server)
            .await;

        let source = OpenCodeSource::new(
            reqwest::Client::new(),
            "opencode",
            format!("{}/v1", server.uri()),
            Some(SecretString::from("key")),
        );
        let models = source.fetch().await.expect("catalog");

        assert_eq!(models.len(), 1);
        assert_eq!(models[0].0, "deepseek-v4-flash-free");
        assert!(models[0].1.supports_tools);
        assert_eq!(models[0].1.capabilities, vec![ModelCapability::ToolUse]);
    }

    #[test]
    fn explicit_missing_tool_support_is_not_overridden() {
        let entry: ModelEntry = serde_json::from_value(serde_json::json!({
            "id": "text-only",
            "supported_parameters": ["temperature"]
        }))
        .expect("entry");

        assert!(derive(&entry).is_none());
    }
}
