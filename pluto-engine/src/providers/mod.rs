pub mod google;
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

use crate::config::ProvidersConfig;
use crate::registry::{Named, Registry};
use crate::store::Message;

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
const GOOGLE_KEY_ENV: &str = "GEMINI_API_KEY";
const LMSTUDIO_KEY_ENV: &str = "DUMMY_KEY";

/// The credential variables the configured providers read.
///
/// Tools run with these removed from their environment, so a shell command
/// cannot echo back the key this process authenticates with.
pub fn credential_environment(config: &ProvidersConfig) -> Vec<String> {
    let configured = [
        (config.openrouter.is_some(), OPENROUTER_KEY_ENV),
        (config.google.is_some(), GOOGLE_KEY_ENV),
        (config.lmstudio.is_some(), LMSTUDIO_KEY_ENV),
    ];
    configured
        .into_iter()
        .filter(|(present, _)| *present)
        .map(|(_, name)| name.to_string())
        .collect()
}

pub async fn build_registry(config: &ProvidersConfig) -> Result<LlmProviderRegistry> {
    let mut registry: LlmProviderRegistry = Registry::new();
    let client = reqwest::Client::new();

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

    if let Some(g_cfg) = &config.google {
        let api_key = std::env::var(GOOGLE_KEY_ENV).context("Missing GEMINI_API_KEY")?;
        registry.add(Arc::new(google::GoogleProvider {
            client: client.clone(),
            model: g_cfg.model.clone(),
            api_key,
        }));
    }

    if let Some(lm_cfg) = &config.lmstudio {
        // Fallback to "lm-studio" if the env var isn't perfectly set
        let api_key = std::env::var(LMSTUDIO_KEY_ENV).unwrap_or_else(|_| "lm-studio".to_string());

        let mut base_url = lm_cfg
            .base_url
            .clone()
            .unwrap_or_else(|| "http://localhost:1234/v1".to_string());
        // Ensure it points to the chat completions endpoint if just the base path was given
        if !base_url.ends_with("/chat/completions") {
            base_url = format!("{}/chat/completions", base_url.trim_end_matches('/'));
        }

        registry.add(Arc::new(openai::OpenAiCompatibleProvider::new(
            client.clone(),
            base_url,
            lm_cfg.model.clone(),
            api_key,
            "lmstudio",
        )));
    }

    Ok(registry)
}
