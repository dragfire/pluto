//! OpenCode Go's catalog adapter. Its OpenAI list entries include capability
//! and limit metadata that Zen's catalog does not publish.

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;
use std::fmt;

use super::{
    CachedModel, CredentialCheck, DiscoveredModel, DiscoveryIssue, DiscoveryResult, ModelSource,
    ModelSourceError, UpstreamModelId,
};
use crate::config::{CapabilityEvidence, ModelCapability, ReasoningEffort, ReasoningStyle};
use crate::credentials::SecretString;

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct GoModelEntry {
    id: String,
    name: String,
    #[serde(rename = "type")]
    model_type: Option<String>,
    limit: GoLimits,
    capabilities: Option<GoCapabilities>,
    modalities: Option<GoModalities>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct GoLimits {
    context: Option<u32>,
    output: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct GoCapabilities {
    tools: Option<GoSupport>,
    reasoning: Option<GoReasoning>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct GoSupport {
    supported: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct GoReasoning {
    supported: Option<bool>,
    effort: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct GoModalities {
    input: Option<Vec<String>>,
}

/// Reads the Go-specific inference model list from `{base_url}/models`.
pub struct OpenCodeGoSource {
    client: reqwest::Client,
    provider: String,
    base_url: String,
    api_key: Option<SecretString>,
}

impl fmt::Debug for OpenCodeGoSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OpenCodeGoSource")
            .field("provider", &self.provider)
            .finish_non_exhaustive()
    }
}

impl OpenCodeGoSource {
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
impl ModelSource for OpenCodeGoSource {
    fn provider(&self) -> &str {
        &self.provider
    }

    async fn discover(&self) -> Result<DiscoveryResult, ModelSourceError> {
        let mut request = self.client.get(self.catalog_url());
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
        let value = super::bounded_catalog_json(&self.provider, response).await?;
        parse_catalog(&self.provider, value)
    }

    async fn verify_credential(&self) -> Result<CredentialCheck, ModelSourceError> {
        Ok(CredentialCheck::Unsupported)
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
        let entry = match serde_json::from_value::<GoModelEntry>(item.clone()) {
            Ok(entry) => entry,
            Err(_) => {
                issues.push(DiscoveryIssue {
                    model: item.get("id").and_then(Value::as_str).map(str::to_string),
                    reason: "entry has invalid OpenCode Go fields".to_string(),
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
        // The Go list also includes decision and embedding APIs. Pluto's
        // conversational provider consumes chat models only, so these are
        // intentionally outside this catalog rather than partial failures.
        if entry
            .model_type
            .as_deref()
            .is_some_and(|model_type| model_type != "chat")
        {
            continue;
        }
        let Some(id) = UpstreamModelId::new(entry.id.clone()) else {
            issues.push(DiscoveryIssue {
                model: None,
                reason: "entry id is empty".to_string(),
            });
            continue;
        };
        let (facts, entry_issues) = derive(&entry);
        entries.push(DiscoveredModel { id, facts });
        for reason in entry_issues {
            issues.push(DiscoveryIssue {
                model: Some(entry.id.clone()),
                reason,
            });
        }
    }

    if issues.is_empty() {
        Ok(DiscoveryResult::complete(entries))
    } else {
        Ok(DiscoveryResult::incomplete(entries, issues))
    }
}

fn derive(entry: &GoModelEntry) -> (CachedModel, Vec<String>) {
    let mut issues = Vec::new();
    let tool_support = entry
        .capabilities
        .as_ref()
        .and_then(|capabilities| capabilities.tools.as_ref())
        .and_then(|tools| tools.supported)
        .map_or(CapabilityEvidence::Unknown, |supported| {
            if supported {
                CapabilityEvidence::Supported
            } else {
                CapabilityEvidence::Unsupported
            }
        });

    let reasoning = entry
        .capabilities
        .as_ref()
        .and_then(|capabilities| capabilities.reasoning.as_ref());
    let mut support_efforts = Vec::new();
    let mut reasoning_style = ReasoningStyle::None;
    let mut reasoning_capabilities = Vec::new();
    if let Some(reasoning) = reasoning {
        match reasoning.supported {
            Some(true) => {
                reasoning_capabilities.push(ModelCapability::Thinking);
                if let Some(effort) = &reasoning.effort {
                    for value in effort {
                        // `none` is a known reasoning toggle. Pluto represents
                        // it as the empty/no-effort choice in the UI rather
                        // than as a positive reasoning level.
                        if value == "none" {
                            continue;
                        }
                        match parse_effort(value) {
                            Some(effort) if !support_efforts.contains(&effort) => {
                                support_efforts.push(effort);
                            }
                            Some(_) => {}
                            None => issues.push(format!(
                                "unsupported reasoning effort {value:?} was omitted"
                            )),
                        }
                    }
                    if !support_efforts.is_empty() {
                        support_efforts.sort();
                        // Go accepts OpenAI Chat Completions requests. The
                        // catalog's explicit effort list establishes that the
                        // request has a selectable effort; Chat Completions
                        // names that field `reasoning_effort`.
                        reasoning_style = ReasoningStyle::Flat;
                    }
                }
            }
            Some(false) => {}
            None => {
                if reasoning
                    .effort
                    .as_ref()
                    .is_some_and(|efforts| !efforts.is_empty())
                {
                    issues.push(
                        "reasoning effort levels were omitted because reasoning support is unknown"
                            .to_string(),
                    );
                }
            }
        }
    }

    let mut capabilities = Vec::new();
    if tool_support == CapabilityEvidence::Supported {
        capabilities.push(ModelCapability::ToolUse);
    }
    if let Some(modalities) = &entry.modalities
        && let Some(input) = &modalities.input
    {
        for modality in input {
            let kind = modality.split('/').next().unwrap_or(modality);
            let capability = match kind {
                "image" => Some(ModelCapability::ImageIn),
                "video" => Some(ModelCapability::VideoIn),
                "audio" => Some(ModelCapability::AudioIn),
                _ => None,
            };
            if let Some(capability) = capability
                && !capabilities.contains(&capability)
            {
                capabilities.push(capability);
            }
        }
    }
    for capability in reasoning_capabilities {
        if !capabilities.contains(&capability) {
            capabilities.push(capability);
        }
    }

    (
        CachedModel {
            display_name: (!entry.name.is_empty()).then(|| entry.name.clone()),
            max_context_size: positive_limit(entry.limit.context, "context", &mut issues),
            max_output_size: positive_limit(entry.limit.output, "output", &mut issues),
            capabilities,
            support_efforts,
            reasoning_style,
            tool_support,
            ..CachedModel::default()
        },
        issues,
    )
}

fn positive_limit(value: Option<u32>, name: &str, issues: &mut Vec<String>) -> Option<u32> {
    match value {
        Some(0) => {
            issues.push(format!("zero {name} limit was omitted"));
            None
        }
        value => value,
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const FIXTURE: &str = include_str!("../../tests/fixtures/opencode_go_models.json");

    #[test]
    fn live_go_catalog_fields_become_neutral_model_facts() {
        let result = parse_catalog(
            "opencode-go",
            serde_json::from_str(FIXTURE).expect("fixture"),
        )
        .expect("catalog parses");
        assert_eq!(result.entries.len(), 34);
        assert_eq!(result.issues, Vec::new());
        assert!(result.enumeration.is_complete());
        let model = result
            .entries
            .iter()
            .find(|model| model.id.as_str() == "deepseek-v4.1-flash")
            .expect("DeepSeek entry");

        assert_eq!(
            model.facts.display_name.as_deref(),
            Some("DeepSeek V4.1 Flash 1214")
        );
        assert_eq!(model.facts.max_context_size, Some(1_000_000));
        assert_eq!(model.facts.max_output_size, Some(384_000));
        assert_eq!(model.facts.tool_support, CapabilityEvidence::Supported);
        assert!(model.facts.capabilities.contains(&ModelCapability::ToolUse));
        assert!(model.facts.capabilities.contains(&ModelCapability::ImageIn));
        assert!(
            model
                .facts
                .capabilities
                .contains(&ModelCapability::Thinking)
        );
        assert_eq!(model.facts.reasoning_style, ReasoningStyle::Flat);
        assert_eq!(
            model.facts.support_efforts,
            vec![
                ReasoningEffort::Low,
                ReasoningEffort::High,
                ReasoningEffort::Max
            ]
        );
    }

    #[test]
    fn explicit_unsupported_and_missing_capabilities_stay_distinct() {
        let result = parse_catalog(
            "opencode-go",
            serde_json::json!({
                "data": [
                    {"id": "unsupported", "capabilities": {"tools": {"supported": false}, "reasoning": {"supported": false}}},
                    {"id": "unknown"}
                    ,{"id": "reasoning-no-controls", "capabilities": {"reasoning": {"supported": true}}}
                ]
            }),
        )
        .expect("catalog parses");

        assert_eq!(
            result.entries[0].facts.tool_support,
            CapabilityEvidence::Unsupported
        );
        assert_eq!(
            result.entries[1].facts.tool_support,
            CapabilityEvidence::Unknown
        );
        assert!(
            !result.entries[0]
                .facts
                .capabilities
                .contains(&ModelCapability::Thinking)
        );
        assert!(
            !result.entries[1]
                .facts
                .capabilities
                .contains(&ModelCapability::Thinking)
        );
        let reasoning = &result.entries[2].facts;
        assert!(reasoning.capabilities.contains(&ModelCapability::Thinking));
        assert!(
            !reasoning
                .capabilities
                .contains(&ModelCapability::AlwaysThinking)
        );
        assert_eq!(reasoning.reasoning_style, ReasoningStyle::None);
    }

    #[test]
    fn malformed_entries_and_unknown_efforts_are_reported_without_dropping_valid_models() {
        let result = parse_catalog(
            "opencode-go",
            serde_json::json!({
                "data": [
                    {"id": "good", "capabilities": {"tools": {"supported": true}}},
                    {"id": "bad-limits", "limit": {"context": "large"}},
                    {"id": "unknown-effort", "capabilities": {"reasoning": {"supported": true, "effort": ["ultra"]}}},
                    {"id": "embedding", "type": "embedding"},
                    {"id": "decision", "type": "decision"}
                ]
            }),
        )
        .expect("catalog envelope parses");

        assert_eq!(result.entries.len(), 2);
        assert!(
            result
                .entries
                .iter()
                .any(|model| model.id.as_str() == "good")
        );
        let unknown = result
            .entries
            .iter()
            .find(|model| model.id.as_str() == "unknown-effort")
            .expect("model with unknown effort remains available");
        assert_eq!(unknown.facts.reasoning_style, ReasoningStyle::None);
        assert!(unknown.facts.support_efforts.is_empty());
        assert_eq!(result.issues.len(), 2);
        assert!(!result.enumeration.is_complete());
    }

    #[test]
    fn live_none_effort_is_a_known_no_effort_choice() {
        let result = parse_catalog(
            "opencode-go",
            serde_json::from_str(FIXTURE).expect("fixture"),
        )
        .expect("catalog parses");
        let model = result
            .entries
            .iter()
            .find(|model| model.id.as_str() == "gpt-6-luna")
            .expect("GPT-6 Luna entry");

        assert_eq!(
            model.facts.support_efforts,
            vec![
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
                ReasoningEffort::Xhigh,
                ReasoningEffort::Max,
            ]
        );
        assert_eq!(model.facts.reasoning_style, ReasoningStyle::Flat);
        assert!(result.enumeration.is_complete());
    }

    #[test]
    fn supported_reasoning_without_effort_controls_is_not_marked_always_on() {
        let result = parse_catalog(
            "opencode-go",
            serde_json::from_str(FIXTURE).expect("fixture"),
        )
        .expect("catalog parses");
        let model = result
            .entries
            .iter()
            .find(|model| model.id.as_str() == "mimo-v2.6-flash")
            .expect("MiMo entry");

        assert!(
            model
                .facts
                .capabilities
                .contains(&ModelCapability::Thinking)
        );
        assert!(
            !model
                .facts
                .capabilities
                .contains(&ModelCapability::AlwaysThinking)
        );
        assert!(model.facts.support_efforts.is_empty());
        assert_eq!(model.facts.reasoning_style, ReasoningStyle::None);
    }

    #[tokio::test]
    async fn source_reads_real_go_schema_and_skips_non_chat_apis() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(FIXTURE, "application/json"))
            .expect(1)
            .mount(&server)
            .await;

        let source = OpenCodeGoSource::new(
            reqwest::Client::new(),
            "opencode-go",
            format!("{}/v1", server.uri()),
            Some(SecretString::from("go-key")),
        );
        let result = source.discover().await.expect("Go catalog discovery");
        assert_eq!(result.entries.len(), 34);
        assert!(result.issues.is_empty());
        assert!(result.enumeration.is_complete());
    }

    #[tokio::test]
    async fn non_success_status_is_reported_without_reading_an_unbounded_body() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(403).set_body_string("forbidden"))
            .mount(&server)
            .await;
        let source = OpenCodeGoSource::new(
            reqwest::Client::new(),
            "opencode-go",
            format!("{}/v1", server.uri()),
            None,
        );

        let error = source.discover().await.expect_err("403 is surfaced");
        assert!(matches!(
            error,
            ModelSourceError::Status { status: 403, .. }
        ));
    }
}
