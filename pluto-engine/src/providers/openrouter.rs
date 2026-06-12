use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::Deserialize;

use crate::providers::{LlmProvider, LlmResponse, ToolCall};
use crate::registry::Named;
use crate::store::{Message, Role};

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
