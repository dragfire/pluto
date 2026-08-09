pub mod openai;
pub mod openai_types;
pub mod openrouter;
pub mod utils;

use std::pin::Pin;
use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use futures::Stream;
use serde::{Deserialize, Serialize};

use crate::config::{ModelConfig, ProvidersConfig};
use crate::registry::{Named, Registry};
use crate::store::Message;
use std::collections::BTreeMap;

// --------- Streaming ------------
#[derive(Debug)]
pub enum StreamEvent {
    // A chunk of text content
    TextChunk(String),

    // A chunk of Reasoning (CoT) text
    ReasoningChunk(String),

    ToolCalls(Vec<ToolCall>),

    // Terminal event: stream is complete
    Done {
        stop_reason: StopReason,
        usage: Option<TokenUsage>,
    },

    // An error occurred mid-stream
    Error(String),
}

#[derive(Debug, Clone)]
pub enum StopReason {
    EndTurn,
    MaxTokens,
    ToolCalls,
    Error,
}

#[derive(Debug, Clone)]
pub struct TokenUsage {
    pub input_tokens: u32,
    pub output_tokens: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub struct ToolCallId(String);

impl ToolCallId {
    pub fn new(s: String) -> Self {
        Self(s)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for ToolCallId {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl From<&str> for ToolCallId {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ToolCall {
    pub id: ToolCallId,
    pub name: String,
    pub args: String,
}

type TokenStream = Pin<Box<dyn Stream<Item = Result<StreamEvent>> + Send>>;

pub trait SseStreamParser: Send + 'static {
    fn parse_event(&mut self, event: eventsource_stream::Event) -> Result<Vec<StreamEvent>>;
}

#[async_trait]
pub trait LlmProvider: Named + Send + Sync {
    // Returns a token stream
    async fn stream(&self, history: &[Message], tools: &[serde_json::Value])
    -> Result<TokenStream>;

    /// Tokens this endpoint accepts for the model it is configured with, when
    /// the provider will say.
    ///
    /// `None` means "did not say" — not "unlimited" — so a caller keeps its
    /// configured value rather than inventing one. Two numbers are easily
    /// confused here and the useful one is this: what the endpoint will accept
    /// today, which for a routed or locally-loaded model is often well below
    /// what the model was trained for.
    async fn context_length(&self) -> Option<u32> {
        None
    }
}

pub type LlmProviderRegistry = Registry<dyn LlmProvider>;

/// Environment variables holding provider credentials.
///
/// Named once and used both to read the key and to hide it, so a provider
/// cannot start reading a secret without that secret also becoming something
/// tools are denied.
const OPENROUTER_KEY_ENV: &str = "OPENROUTER_API_KEY";
const LMSTUDIO_KEY_ENV: &str = "DUMMY_KEY";
const OPENCODE_KEY_ENV: &str = "OPENCODE_API_KEY";

/// Default endpoints for the providers that have a fixed public one.
///
/// All three are API roots, normalized by [`chat_completions_url`] at
/// construction — never the completions URL itself, so there is one form to
/// reason about and one place that appends the path.
const OPENCODE_BASE_URL: &str = "https://opencode.ai/zen/v1";
const LMSTUDIO_BASE_URL: &str = "http://localhost:1234/v1";
const OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";

/// The credential variables the configured providers read.
///
/// Tools run with these removed from their environment, so a shell command
/// cannot echo back the key this process authenticates with.
pub fn credential_environment(config: &ProvidersConfig) -> Vec<String> {
    let configured = [
        (config.openrouter.is_some(), OPENROUTER_KEY_ENV),
        (config.lmstudio.is_some(), LMSTUDIO_KEY_ENV),
        (config.opencode.is_some(), OPENCODE_KEY_ENV),
    ];
    configured
        .into_iter()
        .filter(|(present, _)| *present)
        .map(|(_, name)| name.to_string())
        .collect()
}

/// Point an OpenAI-compatible base URL at its chat-completions endpoint, so a
/// config may give either form.
///
/// Public because every entry point has to agree on it. `pluto run` built its
/// provider from the raw value instead, so the same `base_url` that worked in
/// the TUI produced a 404 from a bare API root — and the 404 arrived as an HTML
/// page, which is not a diagnosis.
pub fn chat_completions_url(base_url: &str) -> String {
    if base_url.ends_with("/chat/completions") {
        base_url.to_string()
    } else {
        format!("{}/chat/completions", base_url.trim_end_matches('/'))
    }
}

/// Build one provider instance per catalog entry and register it under the
/// entry's id.
///
/// Registering by id rather than by `Named::name` is what lets one endpoint
/// serve several models: a provider instance is bound to a single model, so
/// "three OpenRouter models" is three instances that differ only in the model
/// they ask for. The id is the name a person writes in `default_model`.
fn register_catalog(
    registry: &mut LlmProviderRegistry,
    client: &reqwest::Client,
    config: &ProvidersConfig,
    models: &BTreeMap<String, ModelConfig>,
) -> Result<()> {
    for (id, entry) in models {
        let model = entry.model.clone();
        let provider: Arc<dyn LlmProvider> = match entry.provider.as_str() {
            "openrouter" => {
                let key = std::env::var(OPENROUTER_KEY_ENV)
                    .with_context(|| format!("model {id:?} needs {OPENROUTER_KEY_ENV}"))?;
                let base_url = config
                    .openrouter
                    .as_ref()
                    .and_then(|cfg| cfg.base_url.clone());
                Arc::new(openrouter::new_openrouter(
                    client.clone(),
                    model,
                    key,
                    base_url,
                ))
            }
            "google" => {
                anyhow::bail!(
                    "model {id:?} names provider \"google\", which is not implemented; \
                     remove it from [models] or point it at a supported provider"
                );
            }
            name @ ("opencode" | "lmstudio") => {
                let (endpoint, key_env, fallback, default_url) = if name == "opencode" {
                    (
                        config.opencode.as_ref(),
                        OPENCODE_KEY_ENV,
                        None,
                        OPENCODE_BASE_URL,
                    )
                } else {
                    (
                        config.lmstudio.as_ref(),
                        LMSTUDIO_KEY_ENV,
                        // A local server authenticates with anything.
                        Some("lm-studio".to_string()),
                        LMSTUDIO_BASE_URL,
                    )
                };
                let key = match (std::env::var(key_env), fallback) {
                    (Ok(key), _) => key,
                    (Err(_), Some(fallback)) => fallback,
                    (Err(_), None) => {
                        anyhow::bail!("model {id:?} needs {key_env}");
                    }
                };
                let base_url = endpoint
                    .and_then(|cfg| cfg.base_url.clone())
                    .unwrap_or_else(|| default_url.to_string());
                Arc::new(openai::OpenAiCompatibleProvider::new(
                    client.clone(),
                    chat_completions_url(&base_url),
                    model,
                    key,
                    if name == "opencode" {
                        "opencode"
                    } else {
                        "lmstudio"
                    },
                ))
            }
            other => anyhow::bail!(
                "model {id:?} names unknown provider {other:?}; \
                 expected one of: openrouter, opencode, lmstudio"
            ),
        };
        registry.register(id.clone(), provider);
    }
    Ok(())
}

pub async fn build_registry(
    config: &ProvidersConfig,
    models: &BTreeMap<String, ModelConfig>,
) -> Result<LlmProviderRegistry> {
    let mut registry: LlmProviderRegistry = Registry::new();
    let client = reqwest::Client::new();

    if let Some(oc_cfg) = &config.opencode {
        let api_key = std::env::var(OPENCODE_KEY_ENV).context("Missing OPENCODE_API_KEY")?;
        let base_url = oc_cfg
            .base_url
            .clone()
            .unwrap_or_else(|| OPENCODE_BASE_URL.to_string());
        registry.add(Arc::new(openai::OpenAiCompatibleProvider::new(
            client.clone(),
            chat_completions_url(&base_url),
            oc_cfg.model.clone(),
            api_key,
            "opencode",
        )));
    }

    if let Some(or_cfg) = &config.openrouter {
        let api_key = std::env::var(OPENROUTER_KEY_ENV).context("Missing OPENROUTER_API_KEY")?;
        let model = or_cfg.model.clone();
        registry.add(Arc::new(openrouter::new_openrouter(
            client.clone(),
            model,
            api_key,
            or_cfg.base_url.clone(),
        )));
    }

    // `google` parses (`ProvidersConfig::google`) but there is no working
    // `GoogleProvider` to construct, so the section is skipped rather than
    // registered — registering it is what made the first use panic.
    //
    // A warning, not a `bail!`: an unreferenced `[providers.google]` section is
    // dead configuration, and refusing to start over it breaks sessions that
    // never asked for google. The case that *is* fatal — a catalog entry whose
    // `provider = "google"`, i.e. someone actually trying to use it — is
    // rejected in `register_catalog` above, at the point of use.
    if config.google.is_some() {
        tracing::warn!(
            "[providers.google] is configured but the google provider is not implemented; \
             the section is ignored. Remove it from your config to silence this."
        );
    }

    if let Some(lm_cfg) = &config.lmstudio {
        // Fallback to "lm-studio" if the env var isn't perfectly set
        let api_key = std::env::var(LMSTUDIO_KEY_ENV).unwrap_or_else(|_| "lm-studio".to_string());

        let base_url = lm_cfg
            .base_url
            .clone()
            .unwrap_or_else(|| LMSTUDIO_BASE_URL.to_string());

        registry.add(Arc::new(openai::OpenAiCompatibleProvider::new(
            client.clone(),
            chat_completions_url(&base_url),
            lm_cfg.model.clone(),
            api_key,
            "lmstudio",
        )));
    }

    // Registered last so a catalog id always wins over a bare provider name
    // that happens to collide with it.
    register_catalog(&mut registry, &client, config, models)?;

    Ok(registry)
}

#[cfg(test)]
mod catalog_tests {
    use super::*;
    use crate::config::{GoogleConfig, OpenRouterConfig};

    fn catalog(entries: &[(&str, &str, &str)]) -> BTreeMap<String, ModelConfig> {
        entries
            .iter()
            .map(|(id, provider, model)| {
                (
                    (*id).to_string(),
                    ModelConfig {
                        provider: (*provider).to_string(),
                        model: (*model).to_string(),
                        max_context_size: None,
                    },
                )
            })
            .collect()
    }

    /// One endpoint, several models: each catalog entry becomes its own
    /// provider instance registered under the entry's id, since an instance is
    /// bound to a single model.
    ///
    /// Uses lmstudio because a local server authenticates with anything, so the
    /// registration is exercised without a test mutating process environment
    /// that its neighbours read.
    #[test]
    fn catalog_registers_one_instance_per_model_id() {
        let config = ProvidersConfig {
            lmstudio: Some(OpenRouterConfig {
                model: "local-model".to_string(),
                base_url: Some("http://localhost:1234/v1".to_string()),
            }),
            ..Default::default()
        };
        let models = catalog(&[
            ("local/small", "lmstudio", "qwen-small"),
            ("local/large", "lmstudio", "qwen-large"),
        ]);

        let mut registry: LlmProviderRegistry = Registry::new();
        register_catalog(&mut registry, &reqwest::Client::new(), &config, &models).unwrap();

        assert!(registry.get("local/small").is_some());
        assert!(registry.get("local/large").is_some());
        assert_eq!(registry.values().count(), 2);
    }

    /// An endpoint with no anonymous fallback fails at startup with the name of
    /// the variable to set, rather than building a provider that 401s on the
    /// first turn.
    #[test]
    fn a_catalog_entry_without_its_credential_names_the_variable() {
        // Only meaningful when the ambient environment has no key; a developer
        // machine with one configured is not a failing test.
        if std::env::var(OPENCODE_KEY_ENV).is_ok() {
            return;
        }
        let models = catalog(&[(
            "opencode/deepseek-v4-flash-free",
            "opencode",
            "deepseek-v4-flash-free",
        )]);
        let error = register_catalog(
            &mut Registry::new(),
            &reqwest::Client::new(),
            &ProvidersConfig::default(),
            &models,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains(OPENCODE_KEY_ENV), "{error}");
    }

    /// A typo in `provider` names a real endpoint or fails loudly at startup —
    /// it must not silently produce a registry the session cannot dial.
    #[test]
    fn catalog_rejects_an_unknown_provider() {
        let models = catalog(&[("some/model", "openai", "gpt-4")]);
        let mut registry: LlmProviderRegistry = Registry::new();
        let error = register_catalog(
            &mut registry,
            &reqwest::Client::new(),
            &ProvidersConfig::default(),
            &models,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("some/model"), "{error}");
        assert!(error.contains("openrouter"), "{error}");
    }

    #[test]
    fn base_url_reaches_chat_completions_from_either_form() {
        assert_eq!(
            chat_completions_url("https://opencode.ai/zen/v1"),
            "https://opencode.ai/zen/v1/chat/completions"
        );
        assert_eq!(
            chat_completions_url("https://opencode.ai/zen/v1/"),
            "https://opencode.ai/zen/v1/chat/completions"
        );
        assert_eq!(
            chat_completions_url("https://opencode.ai/zen/v1/chat/completions"),
            "https://opencode.ai/zen/v1/chat/completions"
        );
    }

    /// Regression for the defect this module exists to prevent: `google` was
    /// accepted by `[providers.google]`, registered as a usable provider, and
    /// its `stream` was `unimplemented!()` — selecting it panicked the process
    /// on the first message.
    ///
    /// The section must not produce a registered provider. It must also not
    /// stop the registry building: a stale, unreferenced `[providers.google]`
    /// is dead configuration, and a real config in the wild had one while
    /// using an entirely different default model. Refusing to start over it
    /// would break sessions that never asked for google — the fatal case is a
    /// catalog entry naming it, covered below.
    #[tokio::test]
    async fn a_stray_google_section_is_ignored_rather_than_registered_or_fatal() {
        let config = ProvidersConfig {
            google: Some(GoogleConfig {
                model: "gemini-2.0-flash".to_string(),
            }),
            ..Default::default()
        };

        let registry = build_registry(&config, &BTreeMap::new())
            .await
            .expect("a stray [providers.google] must not stop the registry building");
        assert!(
            registry.get("google").is_none(),
            "google must not be registered; registering it is what panicked"
        );
    }

    /// A catalog entry naming `provider = "google"` gets the same fail-fast
    /// treatment as `[providers.google]`, rather than falling into the
    /// generic "unknown provider" branch (whose message no longer mentions
    /// google as a valid option, so that path would be actively misleading).
    #[test]
    fn a_catalog_entry_naming_google_is_rejected_with_a_clear_error() {
        let models = catalog(&[("some/model", "google", "gemini-2.0-flash")]);
        let error = register_catalog(
            &mut Registry::new(),
            &reqwest::Client::new(),
            &ProvidersConfig::default(),
            &models,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("some/model"), "{error}");
        assert!(error.contains("not implemented"), "{error}");
    }
}

/// Guards against the class of bug the `google` incident was: a provider
/// registered by configuration whose `stream` panics instead of returning an
/// `Err`. Every provider config can actually build has to survive a real
/// request/response cycle without panicking, exercised against a local
/// `wiremock` endpoint so the test needs no network and no credentials.
#[cfg(test)]
mod usable_registry_tests {
    use std::panic::AssertUnwindSafe;

    use futures::{FutureExt, StreamExt};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::store::{Message, Role};

    #[tokio::test]
    async fn every_provider_config_can_build_streams_without_panicking() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string("data: [DONE]\n\n"),
            )
            .mount(&server)
            .await;

        let client = reqwest::Client::new();
        let endpoint = format!("{}/chat/completions", server.uri());

        // Every provider the catalog currently accepts (`openrouter`,
        // `opencode`, `lmstudio`) is an `OpenAiCompatibleProvider` under a
        // different name; `google` is deliberately absent — it is no longer
        // something config accepts (see `catalog_tests`).
        let providers: Vec<Arc<dyn LlmProvider>> = vec![
            Arc::new(openai::OpenAiCompatibleProvider::new(
                client.clone(),
                endpoint.clone(),
                "local-model".to_string(),
                "key".to_string(),
                "lmstudio",
            )),
            Arc::new(openai::OpenAiCompatibleProvider::new(
                client.clone(),
                endpoint.clone(),
                "deepseek-v4-flash-free".to_string(),
                "key".to_string(),
                "opencode",
            )),
            Arc::new(openrouter::new_openrouter(
                client.clone(),
                "some/model".to_string(),
                "key".to_string(),
                Some(endpoint.clone()),
            )),
        ];

        let history = vec![Message {
            role: Role::User,
            content: "hi".to_string(),
            tool_call_id: None,
            tool_calls: Vec::new(),
            reasoning: None,
        }];

        for provider in providers {
            let name = provider.name();
            // `catch_unwind` turns a stray `unimplemented!()`/`panic!()` deep
            // in a provider into a normal test failure that names the
            // provider, instead of aborting the whole test binary the way an
            // unwound async panic otherwise would.
            let outcome = AssertUnwindSafe(async {
                let mut stream = provider.stream(&history, &[]).await?;
                while let Some(event) = stream.next().await {
                    event?;
                }
                Ok::<(), anyhow::Error>(())
            })
            .catch_unwind()
            .await;

            match outcome {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    panic!("provider {name:?} returned an error instead of succeeding: {err}")
                }
                Err(_) => panic!("provider {name:?} panicked while streaming"),
            }
        }
    }
}
