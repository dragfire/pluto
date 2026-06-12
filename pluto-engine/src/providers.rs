use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::config::ProvidersConfig;
use crate::registry::{Named, Registry};
use crate::store::{Message, Role};

// ── Public domain types ───────────────────────────────────────────────────────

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

// ── Trait ─────────────────────────────────────────────────────────────────────

#[async_trait]
pub trait LlmProvider: Named + Send + Sync {
    async fn send_messages(
        &self,
        history: &[Message],
        tools: &[serde_json::Value],
    ) -> Result<LlmResponse>;
}

pub type LlmProviderRegistry = Registry<dyn LlmProvider>;

// ── OpenRouter response schema (private parsing types) ────────────────────────

#[derive(Deserialize)]
struct OpenRouterResponse {
    choices: Vec<OaChoice>,
}

#[derive(Deserialize)]
struct OaChoice {
    message: OaMessage,
}

#[derive(Deserialize)]
struct OaMessage {
    content: Option<String>,
    tool_calls: Option<Vec<OaToolCall>>,
}

#[derive(Deserialize)]
struct OaToolCall {
    id: String,
    function: OaFunction,
}

#[derive(Deserialize)]
struct OaFunction {
    name: String,
    arguments: String,
}

// ── OpenRouter provider ───────────────────────────────────────────────────────

pub struct OpenRouterProvider {
    pub client: reqwest::Client,
    pub model: String,
    pub api_key: String,
}

impl Named for OpenRouterProvider {
    fn name(&self) -> &'static str {
        "openrouter"
    }
}

#[async_trait]
impl LlmProvider for OpenRouterProvider {
    async fn send_messages(
        &self,
        history: &[Message],
        tools: &[serde_json::Value],
    ) -> Result<LlmResponse> {
        let messages: Vec<serde_json::Value> = history
            .iter()
            .map(|msg| {
                let role = match msg.role {
                    Role::System => "system",
                    Role::User => "user",
                    Role::Assistant => "assistant",
                    Role::Tool => "tool",
                };
                let mut json = serde_json::json!({ "role": role, "content": msg.content });
                if let Some(id) = &msg.tool_call_id {
                    json["tool_call_id"] = serde_json::json!(id);
                }
                json
            })
            .collect();

        let mut payload = serde_json::json!({
            "model": self.model,
            "messages": messages,
        });

        // Only send tools if there are any — some models reject an empty array
        if !tools.is_empty() {
            payload["tools"] = serde_json::json!(tools);
            payload["tool_choice"] = serde_json::json!("auto");
        }

        tracing::debug!("Sending request to OpenRouter...");

        let response = self
            .client
            .post("https://openrouter.ai/api/v1/chat/completions")
            .bearer_auth(&self.api_key)
            .json(&payload)
            .send()
            .await
            .context("Network error hitting OpenRouter")?;

        // Check HTTP error codes before parsing body
        let status = response.status();
        let body = response.text().await.context("Failed to read response body")?;

        if !status.is_success() {
            tracing::error!(status = %status, body = %body, "OpenRouter API error");
            anyhow::bail!("OpenRouter API error {}: {}", status, body);
        }

        tracing::debug!("Received OpenRouter response ({} bytes)", body.len());

        let parsed: OpenRouterResponse = serde_json::from_str(&body)
            .context("Failed to deserialize OpenRouter response")?;

        let message = &parsed
            .choices
            .into_iter()
            .next()
            .context("OpenRouter returned empty choices")?
            .message;

        // Tool calls take priority over text
        if let Some(raw_calls) = &message.tool_calls {
            let calls: Vec<ToolCall> = raw_calls
                .iter()
                .map(|c| ToolCall {
                    id: c.id.clone(),
                    name: c.function.name.clone(),
                    args: c.function.arguments.clone(),
                })
                .collect();

            if !calls.is_empty() {
                tracing::debug!(count = calls.len(), "LLM requested tool calls");
                return Ok(LlmResponse::ToolCalls(calls));
            }
        }

        let text = message
            .content
            .clone()
            .context("LLM returned neither text nor tool calls")?;

        Ok(LlmResponse::Text(text))
    }
}

// ── Google provider (raw Gemini — kept for reference) ─────────────────────────

pub struct GoogleProvider {
    pub client: reqwest::Client,
    pub model: String,
    pub api_key: String,
}

impl Named for GoogleProvider {
    fn name(&self) -> &'static str {
        "google"
    }
}

#[async_trait]
impl LlmProvider for GoogleProvider {
    async fn send_messages(
        &self,
        history: &[Message],
        _tools: &[serde_json::Value],
    ) -> Result<LlmResponse> {
        let contents: Vec<serde_json::Value> = history
            .iter()
            .map(|msg| {
                let role = match msg.role {
                    Role::User | Role::System => "user",
                    Role::Assistant | Role::Tool => "model",
                };
                let mut json = serde_json::json!({
                    "role": role,
                    "parts": [{ "text": msg.content }]
                });
                if let Some(id) = &msg.tool_call_id {
                    json["tool_call_id"] = serde_json::json!(id);
                }
                json
            })
            .collect();

        let payload = serde_json::json!({ "contents": contents });

        let url = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent?key={}",
            self.model, self.api_key
        );

        tracing::debug!("Sending request to Gemini...");

        let response = self
            .client
            .post(&url)
            .json(&payload)
            .send()
            .await
            .context("Network error hitting Gemini API")?;

        let status = response.status();
        let body = response.text().await.context("Failed to read Gemini response body")?;

        if !status.is_success() {
            tracing::error!(status = %status, body = %body, "Gemini API error");
            anyhow::bail!("Gemini API error {}: {}", status, body);
        }

        let json: serde_json::Value =
            serde_json::from_str(&body).context("Failed to parse Gemini response")?;

        let text = json["candidates"][0]["content"]["parts"][0]["text"]
            .as_str()
            .context("Unexpected Gemini response shape")?
            .to_string();

        Ok(LlmResponse::Text(text))
    }
}

// ── Registry factory ──────────────────────────────────────────────────────────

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
        registry.add(Arc::new(OpenRouterProvider {
            client: client.clone(),
            model,
            api_key,
        }));
    }

    if let Some(g_cfg) = &config.google {
        let api_key = std::env::var("GEMINI_API_KEY").context("Missing GEMINI_API_KEY")?;
        registry.add(Arc::new(GoogleProvider {
            client: client.clone(),
            model: g_cfg.model.clone(),
            api_key,
        }));
    }

    Ok(registry)
}
