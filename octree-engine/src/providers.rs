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

pub fn default_registry() -> LlmProviderRegistry {
    let mut registry: LlmProviderRegistry = LlmProviderRegistry::new();
    let api_key = std::env::var("GEMINI_API_KEY").expect("Missing GEMINI_API_KEY");
    registry.register(
        "google",
        Arc::new(GoogleProvider::new("gemini-2.0-flash", api_key)),
    );
    registry
}
