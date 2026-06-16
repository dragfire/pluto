use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;

use crate::providers::{LlmProvider, LlmResponse, TokenStream};
use crate::registry::Named;
use crate::store::{Message, Role};
use crate::tools::Tool;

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
        let body = response
            .text()
            .await
            .context("Failed to read Gemini response body")?;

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

    async fn stream(
        &self,
        _history: &[Message],
        _tools: &[serde_json::Value],
    ) -> Result<TokenStream> {
        unimplemented!();
    }
}
