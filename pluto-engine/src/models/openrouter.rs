use async_trait::async_trait;
use std::fmt;

use super::{CachedModel, CredentialCheck, ModelSource, ModelSourceError};
use crate::config::{ModelCapability, ReasoningEffort, ReasoningStyle};
use crate::providers::openai_types::{CatalogEntry, ModelCatalog};

/// The parameter names OpenRouter uses in `supported_parameters`. Named here
/// rather than spelled inline at each test site, so a rename upstream is one
/// edit and the derivation table below reads as the rules it implements.
const PARAM_TOOLS: &str = "tools";
const PARAM_REASONING: &str = "reasoning";
const PARAM_REASONING_EFFORT: &str = "reasoning_effort";
const PARAM_INCLUDE_REASONING: &str = "include_reasoning";

/// Reads `GET {base_url}/models` from an OpenRouter-shaped endpoint.
pub struct OpenRouterSource {
    client: reqwest::Client,
    provider: String,
    base_url: String,
    api_key: Option<String>,
}

impl fmt::Debug for OpenRouterSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OpenRouterSource")
            .field("provider", &self.provider)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl OpenRouterSource {
    pub fn new(
        client: reqwest::Client,
        provider: impl Into<String>,
        base_url: impl Into<String>,
        api_key: Option<String>,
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

    /// `GET {root}/key` — OpenRouter's credential endpoint, and the only one
    /// here that actually authenticates. Derived from the catalog URL so both
    /// resolve the API root the same way, whichever form `base_url` was
    /// written in.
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

    async fn fetch(&self) -> Result<Vec<(String, CachedModel)>, ModelSourceError> {
        let mut request = self.client.get(self.catalog_url());
        // OpenRouter serves `/models` unauthenticated, but a proxy standing in
        // front of the same shape usually does not. Send the credential when
        // there is one and let the endpoint ignore it.
        if let Some(key) = &self.api_key {
            request = request.bearer_auth(key);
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
        // `/key` is an OpenRouter management endpoint, not part of the
        // OpenAI-compatible contract. OpenCode Zen and arbitrary compatible
        // gateways may expose `/models` or chat completions without exposing
        // it; setup must not turn their missing management endpoint into a
        // network failure. Their credential is checked by the first request.
        if self.provider != "openrouter" {
            return Ok(CredentialCheck::Unsupported);
        }
        let Some(key) = &self.api_key else {
            return Ok(CredentialCheck::Unsupported);
        };
        let response = self
            .client
            .get(self.key_url())
            .bearer_auth(key)
            .send()
            .await
            .map_err(|source| ModelSourceError::Transport {
                provider: self.provider.clone(),
                source,
            })?;
        match response.status() {
            status if status.is_success() => Ok(CredentialCheck::Valid),
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
                Ok(CredentialCheck::Rejected)
            }
            // Anything else is the endpoint having a bad day, not a verdict on
            // the key. Reporting `Rejected` here would tell someone to go and
            // re-copy a credential that was fine.
            status => {
                tracing::debug!(
                    provider = %self.provider,
                    %status,
                    "credential check was inconclusive"
                );
                Ok(CredentialCheck::Unsupported)
            }
        }
    }
}

/// Turn one catalog entry into a cached model, or drop it.
///
/// Entries without tool support are dropped rather than cached-and-hidden.
/// Pluto is an agent: a model that cannot be sent a `tools` array cannot
/// complete a turn here, so offering it in the picker only buys the user a
/// confusing failure several seconds in. It also halves a ~500-entry list down
/// to something a picker can present.
fn derive(entry: &CatalogEntry) -> Option<(String, CachedModel)> {
    let supports = |parameter: &str| {
        entry
            .supported_parameters
            .iter()
            .any(|name| name == parameter)
    };
    if !supports(PARAM_TOOLS) {
        return None;
    }

    // The nested and flat spellings are mutually exclusive on the wire, and
    // `reasoning` wins when a model advertises both: it is the richer
    // parameter and the one OpenRouter documents as canonical.
    let reasoning_style = if supports(PARAM_REASONING) {
        ReasoningStyle::Nested
    } else if supports(PARAM_REASONING_EFFORT) {
        ReasoningStyle::Flat
    } else {
        ReasoningStyle::None
    };

    let mut capabilities = vec![ModelCapability::ToolUse];
    match reasoning_style {
        ReasoningStyle::Nested | ReasoningStyle::Flat => {
            capabilities.push(ModelCapability::Thinking)
        }
        // `include_reasoning` without a selectable level means the model
        // reasons on every call and only lets you ask to see it — which is
        // exactly `AlwaysThinking`, and exactly the case where sending an
        // effort would be rejected. No OpenRouter model is in this shape
        // today (every one that has `include_reasoning` also has `reasoning`),
        // but the rule is what makes the absence *checked* rather than
        // assumed, and other OpenAI-compatible catalogs do publish it.
        ReasoningStyle::None if supports(PARAM_INCLUDE_REASONING) => {
            capabilities.push(ModelCapability::AlwaysThinking);
        }
        ReasoningStyle::None => {}
    }
    for modality in &entry.architecture.input_modalities {
        match modality.as_str() {
            "image" => capabilities.push(ModelCapability::ImageIn),
            "video" => capabilities.push(ModelCapability::VideoIn),
            "audio" => capabilities.push(ModelCapability::AudioIn),
            // "text" is universal and "file" has no capability of its own.
            _ => {}
        }
    }

    let top_provider = entry.top_provider.as_ref();
    let model = CachedModel {
        display_name: (!entry.name.is_empty()).then(|| entry.name.clone()),
        // The routed endpoint's context length wins over the model's nominal
        // one: it is the number that will actually reject a request.
        max_context_size: top_provider
            .and_then(|provider| provider.context_length)
            .or(entry.context_length),
        max_output_size: top_provider.and_then(|provider| provider.max_completion_tokens),
        capabilities,
        support_efforts: default_efforts(reasoning_style),
        reasoning_style,
        supports_tools: true,
    };
    Some((entry.id.clone(), model))
}

/// The reasoning levels a synced model is offered at.
///
/// OpenRouter publishes *that* a model takes an effort but not *which* values
/// it accepts, so this is deliberately the conservative universal set rather
/// than [`ReasoningEffort::ALL`]. Offering `minimal`/`xhigh`/`max` on a guess
/// puts a value in the picker that answers 400 when chosen — the precise
/// failure this whole change exists to remove. A `config.toml` entry may still
/// widen it for a model known to accept more.
fn default_efforts(style: ReasoningStyle) -> Vec<ReasoningEffort> {
    match style {
        ReasoningStyle::None => Vec::new(),
        ReasoningStyle::Nested | ReasoningStyle::Flat => vec![
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A trimmed capture of the live `GET /models` response, covering the
    /// shapes the derivation distinguishes. Refreshing it is a deliberate act:
    /// the rules below are asserted against real field spellings, not against
    /// what the code happens to read.
    const FIXTURE: &str = include_str!("../../tests/fixtures/openrouter_models.json");

    fn derived() -> std::collections::BTreeMap<String, CachedModel> {
        let catalog: ModelCatalog = serde_json::from_str(FIXTURE).expect("fixture parses");
        catalog.data.iter().filter_map(derive).collect()
    }

    #[test]
    fn models_without_tool_support_are_dropped() {
        let models = derived();

        // An image-generation model: it advertises `reasoning` but no `tools`,
        // so it can never complete an agent turn.
        assert!(!models.contains_key("google/gemini-3.1-flash-image"));
        assert!(models.contains_key("anthropic/claude-sonnet-4.5"));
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

    /// Every OpenRouter model that advertises `reasoning_effort` also
    /// advertises `reasoning`, so the nested form must win — the two are
    /// mutually exclusive on the wire and sending both is a rejection.
    #[test]
    fn nested_wins_when_a_model_advertises_both_spellings() {
        let catalog: ModelCatalog = serde_json::from_str(FIXTURE).expect("fixture parses");
        let entry = catalog
            .data
            .iter()
            .find(|entry| entry.id == "z-ai/glm-5.2")
            .expect("fixture entry");
        assert!(
            entry
                .supported_parameters
                .iter()
                .any(|name| name == PARAM_REASONING_EFFORT)
        );

        assert_eq!(
            derived()["z-ai/glm-5.2"].reasoning_style,
            ReasoningStyle::Nested
        );
    }

    /// The case that produced the 400: a tool-capable model with no reasoning
    /// parameter at all must be recorded as taking none, so nothing is sent.
    /// 87 of the 342 tool-capable models on OpenRouter are in this population.
    #[test]
    fn a_model_without_reasoning_takes_no_effort() {
        let models = derived();
        let model = &models["openai/gpt-chat-latest"];

        assert_eq!(model.reasoning_style, ReasoningStyle::None);
        assert!(model.support_efforts.is_empty());
        assert!(!model.capabilities.contains(&ModelCapability::Thinking));
        assert!(
            !model
                .capabilities
                .contains(&ModelCapability::AlwaysThinking)
        );
    }

    #[test]
    fn input_modalities_become_capabilities() {
        let models = derived();

        let sonnet = &models["anthropic/claude-sonnet-4.5"];
        assert!(sonnet.capabilities.contains(&ModelCapability::ImageIn));
        assert!(!sonnet.capabilities.contains(&ModelCapability::AudioIn));

        let seed = &models["bytedance-seed/seed-2-1-turbo"];
        assert!(seed.capabilities.contains(&ModelCapability::VideoIn));
    }

    /// R1's nominal context is 163 840 but the routed endpoint serves 64 000.
    /// The routed number is the one that rejects a request, so it is the one
    /// the context meter has to believe.
    #[test]
    fn the_routed_context_length_wins() {
        let models = derived();

        assert_eq!(
            models["deepseek/deepseek-r1"].max_context_size,
            Some(64_000)
        );
        assert_eq!(models["deepseek/deepseek-r1"].max_output_size, Some(16_000));
    }

    /// `max_completion_tokens: null` is a shape the live catalog really
    /// returns; it must read as "unknown", not fail the whole sync.
    #[test]
    fn a_missing_output_limit_is_not_an_error() {
        let models = derived();

        assert_eq!(models["z-ai/glm-5.2"].max_output_size, None);
        assert_eq!(models["z-ai/glm-5.2"].max_context_size, Some(262_144));
    }

    #[test]
    fn synced_efforts_stay_within_the_universally_accepted_set() {
        let models = derived();

        assert_eq!(
            models["anthropic/claude-sonnet-4.5"].support_efforts,
            vec![
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High
            ]
        );
    }

    #[test]
    fn the_display_name_comes_from_the_catalog() {
        let models = derived();

        assert_eq!(
            models["anthropic/claude-sonnet-4.5"]
                .display_name
                .as_deref(),
            Some("Anthropic: Claude Sonnet 4.5")
        );
    }

    /// `base_url` may be written as the API root or as the completions URL —
    /// `chat_completions_url` accepts both, so the catalog lookup has to as
    /// well, or a config that streams fine cannot sync.
    #[test]
    fn the_catalog_url_is_found_from_either_base_url_form() {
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
    fn the_key_url_resolves_the_same_root_as_the_catalog() {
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

    /// Without a key there is nothing to check, and claiming `Valid` would
    /// assert a guarantee that was never obtained.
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
    async fn non_openrouter_sources_do_not_probe_the_openrouter_key_endpoint() {
        let source = OpenRouterSource::new(
            reqwest::Client::new(),
            "opencode",
            "http://127.0.0.1:1/v1",
            Some("a-key".to_string()),
        );

        assert_eq!(
            source.verify_credential().await.unwrap(),
            CredentialCheck::Unsupported
        );
    }

    /// 401 is a verdict on the key; 500 is the endpoint having a bad day.
    /// Conflating them would send someone to re-copy a credential that was
    /// fine.
    #[tokio::test]
    async fn only_an_auth_status_rejects_the_key() {
        for (status, expected) in [
            (200, CredentialCheck::Valid),
            (401, CredentialCheck::Rejected),
            (403, CredentialCheck::Rejected),
            (500, CredentialCheck::Unsupported),
            (429, CredentialCheck::Unsupported),
        ] {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/v1/key"))
                .respond_with(wiremock::ResponseTemplate::new(status).set_body_string("{}"))
                .mount(&server)
                .await;
            let source = OpenRouterSource::new(
                reqwest::Client::new(),
                "openrouter",
                format!("{}/v1", server.uri()),
                Some("a-key".to_string()),
            );

            assert_eq!(
                source.verify_credential().await.unwrap(),
                expected,
                "status {status}"
            );
        }
    }
}
