use anyhow::{Context, Result};
use async_trait::async_trait;
use futures::StreamExt;
use serde::Deserialize;

use crate::providers::{
    LlmProvider, LlmResponse, StopReason, StreamEvent, TokenStream, TokenUsage, ToolCall,
};
use crate::registry::Named;
use crate::store::{Message, Role};
use crate::tools::Tool;
use std::collections::{BTreeMap, HashMap};
use std::ops::Index;
use std::sync::Arc;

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

// ---------- Stream Types ---------
#[derive(Deserialize, Debug)]
pub struct StreamChunk {
    pub id: String,
    pub object: String,
    pub created: u64,
    pub model: String,
    pub choices: Vec<ChunkChoice>,
    pub usage: Option<ChunkUsage>,
}

#[derive(Deserialize, Debug)]
pub struct ChunkChoice {
    pub index: u32,
    pub delta: ChunkDelta,
    pub finish_reason: Option<String>,
    pub native_finish_reason: Option<String>,
}

#[derive(Deserialize, Debug)]
pub struct ChunkDelta {
    pub role: Option<String>,
    pub content: Option<String>,
    pub reasoning: Option<String>,
    pub tool_calls: Option<Vec<ChunkToolCall>>,
}

#[derive(Deserialize, Debug)]
pub struct ChunkToolCall {
    pub index: u32,

    pub id: Option<String>,
    pub call_type: Option<String>,
    pub function: Option<ChunkFunction>,
}

#[derive(Deserialize, Debug)]
pub struct ChunkFunction {
    pub name: Option<String>,

    pub arguments: Option<String>,
}

#[derive(Deserialize, Debug)]
pub struct ChunkUsage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
}

pub struct OpenRouterProvider {
    pub client: reqwest::Client,
    pub model: String,
    pub api_key: String,
}

impl OpenRouterProvider {}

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
        let body = response
            .text()
            .await
            .context("Failed to read response body")?;

        if !status.is_success() {
            tracing::error!(status = %status, body = %body, "OpenRouter API error");
            anyhow::bail!("OpenRouter API error {}: {}", status, body);
        }

        tracing::debug!("Received OpenRouter response ({} bytes)", body.len());

        let parsed: OpenRouterResponse =
            serde_json::from_str(&body).context("Failed to deserialize OpenRouter response")?;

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

    async fn stream(
        &self,
        history: &[Message],
        tools: &[serde_json::Value],
    ) -> Result<TokenStream> {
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
            "stream": true,
            "stream_options": {
                "include_usage": true
            }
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

        if !status.is_success() {
            let error_body = response.text().await.unwrap_or_default();
            tracing::error!(status = %status, body = %error_body, "OpenRouter streaming API error");
            anyhow::bail!("OpenRouter API error {}: {}", status, error_body);
        }
        let stream = async_stream::stream! {
                    let mut bytes_stream = response.bytes_stream();
                    let mut buffer: Vec<u8> = Vec::new();
                    let mut tool_calls: BTreeMap<u32, ToolCall> = BTreeMap::new();
                    let mut last_usage: Option<TokenUsage> = None;
                    while let Some(chunk_res) = bytes_stream.next().await {
        let chunk  = chunk_res.unwrap();
         buffer.extend_from_slice(&chunk);
                        while let Some(event) = parse_chunk(&mut buffer, &mut tool_calls, &mut last_usage) {
                            let is_done = matches!(event, StreamEvent::Done { .. });
                            yield Ok(event);
                            if is_done {
                                break;
                            }
                        }
                    }

                    yield Ok(StreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                        usage: last_usage,
                    });
                };

        Ok(Box::pin(stream))
    }
}

fn parse_chunk(
    buffer: &mut Vec<u8>,
    tool_calls: &mut BTreeMap<u32, ToolCall>,
    last_usage: &mut Option<TokenUsage>,
) -> Option<StreamEvent> {
    while let Some(index) = buffer.windows(2).position(|w| w == b"\n\n") {
        let event_bytes: Vec<u8> = buffer.drain(..=index + 1).collect();
        if let Ok(text) = String::from_utf8(event_bytes) {
            let clean_text = text.trim();
            tracing::debug!(text = %text, "bytes");

            if let Some(json_str) = clean_text.strip_prefix("data: ") {
                if json_str == "[DONE]" {
                    return Some(StreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                        usage: last_usage.take(),
                    });
                }
                if json_str.starts_with(":") {
                    continue;
                }
                match serde_json::from_str::<StreamChunk>(json_str) {
                    Ok(stream_chunk) => {
                        if let Some(u) = &stream_chunk.usage {
                            *last_usage = Some(TokenUsage {
                                input_tokens: u.prompt_tokens,
                                output_tokens: u.completion_tokens,
                            });
                        }

                        let Some(choice) = stream_chunk.choices.first() else {
                            continue;
                        };

                        // 1. Process tool calls first
                        if let Some(tool_calls_deltas) = &choice.delta.tool_calls {
                            for tool_call_delta in tool_calls_deltas {
                                let entry =
                                    tool_calls.entry(tool_call_delta.index).or_insert(ToolCall {
                                        id: String::new(),
                                        name: String::new(),
                                        args: String::new(),
                                    });

                                if let Some(id) = &tool_call_delta.id {
                                    entry.id = id.clone();
                                }

                                if let Some(func) = &tool_call_delta.function {
                                    if let Some(name) = &func.name {
                                        entry.name = name.clone();
                                    }

                                    if let Some(args) = &func.arguments {
                                        entry.args.push_str(args);
                                    }
                                }
                            }
                        }

                        // 2. Check for completion
                        if let Some(reason) = &choice.finish_reason {
                            if reason == "stop" {
                                return Some(StreamEvent::Done {
                                    stop_reason: StopReason::EndTurn,
                                    usage: last_usage.take(),
                                });
                            }

                            if reason == "tool_calls" {
                                let completed: Vec<ToolCall> =
                                    std::mem::take(tool_calls).into_values().collect();
                                if !completed.is_empty() {
                                    tracing::debug!(assembled_tool_calls = ?completed, "Assembled tool calls");
                                    return Some(StreamEvent::ToolCalls(completed));
                                }
                            }
                        }

                        // 3. Finally, process text chunk
                        if let Some(content) = choice.delta.content.as_ref() {
                            if !content.is_empty() {
                                return Some(StreamEvent::TextChunk(content.to_string()));
                            }
                        }
                    }
                    Err(e) => {
                        tracing::error!(error = %e, payload = %json_str, "Failed to parse SSE chunk");
                        return Some(StreamEvent::Error(e.to_string()));
                    }
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::env;

    use dotenvy::dotenv;

    use super::*;
    use crate::providers::{StopReason, StreamEvent};

    // Helper to test single chunk parsing logic
    fn parse_single_event(payload: &str) -> Option<StreamEvent> {
        let mut buffer = payload.as_bytes().to_vec();
        let mut map: BTreeMap<u32, ToolCall> = BTreeMap::new();
        let mut usage = None;
        parse_chunk(&mut buffer, &mut map, &mut usage)
    }

    #[test]
    fn test_parse_chunk_heartbeat() {
        let result = parse_single_event(": OPENROUTER PROCESSING\n\n");
        assert!(matches!(result, None), "Heartbeats should return None");
    }

    #[test]
    fn test_parse_chunk_text() {
        let chunk = r#"data: {"id":"1","object":"chunk","created":123,"model":"m","choices":[{"index":0,"delta":{"content":"Hello"},"finish_reason":null}]}"#;
        let payload = format!("{}\n\n", chunk);
        let result = parse_single_event(&payload);

        assert!(
            matches!(result, Some(StreamEvent::TextChunk(text)) if text == "Hello"),
            "Expected TextChunk('Hello')"
        );
    }

    #[test]
    fn test_parse_chunk_finish_reason_stop() {
        // This test asserts our fix for the 5-second delay!
        let chunk = r#"data: {"id":"1","object":"chunk","created":123,"model":"m","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#;
        let payload = format!("{}\n\n", chunk);
        let result = parse_single_event(&payload);

        assert!(
            matches!(
                result,
                Some(StreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                    ..
                })
            ),
            "Expected StreamEvent::Done when finish_reason is 'stop'"
        );
    }

    #[test]
    fn test_parse_chunk_explicit_done() {
        let result = parse_single_event("data: [DONE]\n\n");
        assert!(
            matches!(
                result,
                Some(StreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                    ..
                })
            ),
            "Expected StreamEvent::Done when '[DONE]' is received"
        );
    }

    const MOCK_STREAM: &str = r#"
: OPENROUTER PROCESSING

data: {"id":"chatcmpl-123","object":"chat.completion.chunk","created":1694268190,"model":"gpt-4o","choices":[{"index":0,"delta":{"role":"assistant","content":""},"finish_reason":null}]}

data: {"id":"chatcmpl-123","object":"chat.completion.chunk","created":1694268190,"model":"gpt-4o","choices":[{"index":0,"delta":{"content":"Hello"},"finish_reason":null}]}

: OPENROUTER PROCESSING

data: {"id":"chatcmpl-123","object":"chat.completion.chunk","created":1694268190,"model":"gpt-4o","choices":[{"index":0,"delta":{"content":" world"},"finish_reason":null}]}

data: {"id":"chatcmpl-123","object":"chat.completion.chunk","created":1694268190,"model":"gpt-4o","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_abc","type":"function","function":{"name":"get_weather","arguments":""}}]},"finish_reason":null}]}

data: {"id":"chatcmpl-123","object":"chat.completion.chunk","created":1694268190,"model":"gpt-4o","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"loc"}}]},"finish_reason":null}]}

data: {"id":"chatcmpl-123","object":"chat.completion.chunk","created":1694268190,"model":"gpt-4o","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"ation\":\"SF\"}"}}]},"finish_reason":null}]}

data: {"id":"chatcmpl-123","object":"chat.completion.chunk","created":1694268190,"model":"gpt-4o","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":9,"completion_tokens":12,"total_tokens":21}}

data: [DONE]
"#;

    #[tokio::test]
    async fn test_stream() {
        dotenv().ok();
        let provider = OpenRouterProvider {
            client: reqwest::Client::new(),
            model: "openrouter/owl-alpha".to_string(),
            api_key: env::var("OPENROUTER_API_KEY").unwrap(),
        };
        let history = vec![Message {
            role: Role::User,
            content: "Hey, How is it going? read any 1 file in pluto-engine!".to_string(),
            tool_call_id: None,
        }];
        let tools = vec![serde_json::Value::Null];

        let lines = MOCK_STREAM.lines();

        for line in lines {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }

            // 1. Ignore Heartbeats
            if line.starts_with(':') {
                println!("Ignored heartbeat");
                continue;
            }

            // 2. Handle [DONE]
            if line == "data: [DONE]" {
                println!("Stream finished gracefully");
                break;
            }

            // 3. Strip the "data: " prefix and parse the JSON
            if let Some(json_str) = line.strip_prefix("data: ") {
                let chunk: StreamChunk = serde_json::from_str(json_str).unwrap();

                // Your logic here!
                println!("Successfully parsed chunk ID: {:#?}", chunk);
            }
        }

        match provider.stream(&history, &tools).await {
            Ok(event) => {}
            Err(e) => {
                eprintln!("Error: {:?}", e);
            }
        }
    }
}
