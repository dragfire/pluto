use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;

use crate::registry::Registry;
use crate::store::{Message, Role};

pub enum LlmResponse {
    Text(String),
    ToolCall { name: String, args: String },
}

#[async_trait]
pub trait LlmProvider: Send + Sync {
    async fn send_messages(&self, history: &[Message]) -> Result<LlmResponse>;
}

pub type LlmProviderRegistry = Registry<dyn LlmProvider>;

pub struct GoogleProvider {
    pub client: reqwest::Client,
    pub model: String,
    pub api_key: String,
}

impl GoogleProvider {
    pub fn new(model: impl Into<String>, api_key: impl Into<String>) -> Self {
        return GoogleProvider {
            client: reqwest::Client::new(),
            model: model.into(),
            api_key: api_key.into(),
        };
    }
}

#[async_trait]
impl LlmProvider for GoogleProvider {
    async fn send_messages(&self, history: &[Message]) -> Result<LlmResponse> {
        let mut contents = Vec::new();
        for msg in history {
            let role_str = match msg.role {
                Role::User | Role::System => "user",
                Role::Assistant | Role::Tool => "model",
            };
            contents.push(serde_json::json!({
                "role": role_str,
                "parts": [{ "text": msg.content}]
            }));
        }

        let payload = serde_json::json!({
            "contents": contents,
        });

        let url = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent?key={}",
            self.model, self.api_key
        );

        tracing::debug!("Sending request to Gemini...");

        let response = self.client.post(&url).json(&payload).send().await;
        match response {
            Ok(res) => {
                let json_body: serde_json::Value = res
                    .json()
                    .await
                    .context("Failed to parse Gemini JSON response")?;
                if let Some(error) = json_body.get("error") {
                    let code = error["code"].as_u64().unwrap_or(0);
                    let message = error["message"].as_str().unwrap_or("Unknown error");
                    tracing::error!(code = code, message = message, "Gemini API error");
                    anyhow::bail!("Gemini API error {}: {}", code, message);
                }
                tracing::debug!(body = %json_body, "Raw Gemini response");

                let response_text = json_body["candidates"][0]["content"]["parts"][0]["text"]
                    .as_str()
                    .unwrap_or("Error: Gemini returned empty or unexpected format");

                Ok(LlmResponse::Text(response_text.to_string()))
            }
            Err(e) => {
                tracing::error!(error =? e, "Failed to hit Gemini API");
                Err(e).context("Network error hitting Gemini AOI")
            }
        }
    }
}

pub struct OpenRouterProvider {
    pub client: reqwest::Client,
    pub model: String,
    pub api_key: String,
}

#[async_trait]
impl LlmProvider for OpenRouterProvider {
    async fn send_messages(&self, history: &[Message]) -> Result<LlmResponse> {
        let messages: Vec<serde_json::Value> = history
            .iter()
            .map(|msg| {
                let role = match msg.role {
                    Role::System => "system",
                    Role::User => "user",
                    Role::Assistant => "assistant",
                    Role::Tool => "user", // Tool results go back as user turn
                };
                serde_json::json!({ "role": role, "content": msg.content })
            })
            .collect();

        let payload = serde_json::json!({
            "model": self.model,
            "messages": messages,
        });

        let response = self
            .client
            .post("https://openrouter.ai/api/v1/chat/completions")
            .bearer_auth(&self.api_key)
            .json(&payload)
            .send()
            .await
            .context("Network error hitting OpenRouter")?;

        let json: serde_json::Value = response
            .json()
            .await
            .context("Failed to parse OpenRouter response")?;

        tracing::debug!(body = %json, "Raw OpenRouter response");

        if let Some(error) = json.get("error") {
            anyhow::bail!(
                "OpenRouter error: {}",
                error["message"].as_str().unwrap_or("unknown")
            );
        }

        let text = json["choices"][0]["message"]["content"]
            .as_str()
            .unwrap_or("Error: unexpected response format")
            .to_string();

        Ok(LlmResponse::Text(text))
    }
}

// pub fn default_registry() -> LlmProviderRegistry {
//     let mut registry: LlmProviderRegistry = LlmProviderRegistry::new();
//     let api_key = std::env::var("GEMINI_API_KEY").expect("Missing GEMINI_API_KEY");
//     registry.register(
//         "google",
//         Arc::new(GoogleProvider::new("gemini-2.0-flash", api_key)),
//     );
//     registry
// }
//

pub async fn select_best_free_model(client: &reqwest::Client) -> Result<String> {
    let response: serde_json::Value = client
        .get("https://openrouter.ai/api/v1/models")
        .send()
        .await
        .context("Failed to fetch OpenRouter model list")?
        .json()
        .await
        .context("Failed to parse model list")?;

    let best = response["data"]
        .as_array()
        .context("Unexpected model list format")?
        .iter()
        .filter(|m| {
            // Filter for truly free models
            m["pricing"]["prompt"].as_str() == Some("0")
                && m["pricing"]["completion"].as_str() == Some("0")
        })
        .max_by_key(|m| {
            // Pick the one with the largest context window
            m["context_length"].as_u64().unwrap_or(0)
        })
        .and_then(|m| m["id"].as_str())
        .context("No free models found on OpenRouter")?
        .to_string();

    tracing::info!(model = %best, "Auto-selected free model");
    Ok(best)
}

pub async fn default_registry() -> Result<LlmProviderRegistry> {
    let mut registry: LlmProviderRegistry = Registry::new();
    let api_key = std::env::var("OPENROUTER_API_KEY").expect("Missing OPENROUTER_API_KEY");
    let client = reqwest::Client::new();
    let model = select_best_free_model(&client).await?;
    registry.register(
        "openrouter",
        Arc::new(OpenRouterProvider {
            client: reqwest::Client::new(),
            model,
            api_key,
        }),
    );
    Ok(registry)
}
