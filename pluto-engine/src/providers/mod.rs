pub mod google;
pub mod openrouter;

use std::pin::Pin;
use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use futures::Stream;
use serde::{Deserialize, Serialize};

use crate::config::ProvidersConfig;
use crate::registry::{Named, Registry};
use crate::store::Message;
use crate::tools::Tool;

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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub args: String,
}

pub enum LlmResponse {
    Text(String),
    ToolCalls(Vec<ToolCall>),
}

type TokenStream = Pin<Box<dyn Stream<Item = Result<StreamEvent>> + Send>>;

#[async_trait]
pub trait LlmProvider: Named + Send + Sync {
    // Non-streaming
    async fn send_messages(
        &self,
        history: &[Message],
        tools: &[serde_json::Value],
    ) -> Result<LlmResponse>;

    // Returns a streaming response
    async fn stream(&self, history: &[Message], tools: &[serde_json::Value])
    -> Result<TokenStream>;
}

pub type LlmProviderRegistry = Registry<dyn LlmProvider>;

pub async fn select_best_free_model(client: &reqwest::Client) -> Result<String> {
    let response: serde_json::Value = client
        .get("https://openrouter.ai/api/v1/models")
        .send()
        .await
        .context("Failed to fetch OpenRouter model list")?
        .json()
        .await
        .context("Failed to parse model list")?;

    use rand::prelude::IndexedRandom;

    let all_models = response["data"]
        .as_array()
        .context("Unexpected model list format")?;

    let mut valid_models: Vec<_> = all_models
        .iter()
        .filter(|m| {
            m["pricing"]["prompt"].as_str() == Some("0")
                && m["pricing"]["completion"].as_str() == Some("0")
                && m["context_length"].as_u64().unwrap_or(0) >= 32000
        })
        .collect();

    // Fallback to all free models if none meet the context length
    if valid_models.is_empty() {
        valid_models = all_models
            .iter()
            .filter(|m| {
                m["pricing"]["prompt"].as_str() == Some("0")
                    && m["pricing"]["completion"].as_str() == Some("0")
            })
            .collect();
    }

    let best = valid_models
        .choose(&mut rand::rng())
        .and_then(|m| m["id"].as_str())
        .context("No free models found on OpenRouter")?
        .to_string();

    tracing::info!(model = %best, "Auto-selected free model");
    Ok(best)
}

pub async fn build_registry(config: &ProvidersConfig) -> Result<LlmProviderRegistry> {
    let mut registry: LlmProviderRegistry = Registry::new();
    let client = reqwest::Client::new();

    if let Some(or_cfg) = &config.openrouter {
        let api_key = std::env::var("OPENROUTER_API_KEY").context("Missing OPENROUTER_API_KEY")?;
        let model = if or_cfg.model == "auto" {
            select_best_free_model(&client).await?
        } else {
            or_cfg.model.clone()
        };
        registry.add(Arc::new(openrouter::OpenRouterProvider {
            client: client.clone(),
            model,
            api_key,
        }));
    }

    if let Some(g_cfg) = &config.google {
        let api_key = std::env::var("GEMINI_API_KEY").context("Missing GEMINI_API_KEY")?;
        registry.add(Arc::new(google::GoogleProvider {
            client: client.clone(),
            model: g_cfg.model.clone(),
            api_key,
        }));
    }

    Ok(registry)
}
