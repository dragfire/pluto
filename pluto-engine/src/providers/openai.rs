use anyhow::Result;
use async_trait::async_trait;

use crate::{
    providers::{
        LlmProvider, SseStreamParser, StopReason, StreamEvent, TokenStream, TokenUsage, ToolCall,
        openai_types::StreamChunk,
        utils::{ToolCallAssembler, stream_sse},
    },
    registry::Named,
    store::{Message, Role},
};

pub struct OpenAiCompatibleProvider {
    client: reqwest::Client,
    base_url: String,
    model: String,
    api_key: String,
    name: &'static str,
}

impl OpenAiCompatibleProvider {
    pub fn new(
        client: reqwest::Client,
        base_url: String,
        model: String,
        api_key: String,
        name: &'static str,
    ) -> Self {
        Self {
            client,
            base_url,
            model,
            api_key,
            name,
        }
    }
}

impl Named for OpenAiCompatibleProvider {
    fn name(&self) -> &'static str {
        self.name
    }
}

pub struct OpenAiParser {
    tc_assembler: ToolCallAssembler,
    last_usage: Option<TokenUsage>,
}

impl Default for OpenAiParser {
    fn default() -> Self {
        Self::new()
    }
}

impl OpenAiParser {
    pub fn new() -> Self {
        Self {
            tc_assembler: ToolCallAssembler::new(),
            last_usage: None,
        }
    }
}

impl SseStreamParser for OpenAiParser {
    fn parse_event(&mut self, event: eventsource_stream::Event) -> Result<Option<StreamEvent>> {
        let data = event.data;
        let mut last_usage: Option<TokenUsage> = None;

        if data == "[DONE]" {
            tracing::debug!("Stream finished: [DONE] sentinel received");
            return Ok(Some(StreamEvent::Done {
                stop_reason: StopReason::EndTurn,
                usage: last_usage,
            }));
        }
        let stream_chunk: StreamChunk = serde_json::from_str::<StreamChunk>(&data)?;
        if let Some(u) = &stream_chunk.usage {
            self.last_usage = Some(TokenUsage {
                input_tokens: u.prompt_tokens,
                output_tokens: u.completion_tokens,
            });
        }
        let Some(choice) = stream_chunk.choices.first() else {
            return Ok(None);
        };

        // 1. Process tool calls first
        if let Some(tc_deltas) = &choice.delta.tool_calls {
            for tc_delta in tc_deltas {
                if let Some(id) = &tc_delta.id {
                    self.tc_assembler.push_id(tc_delta.index, id.clone());
                }

                if let Some(func) = &tc_delta.function {
                    if let Some(name) = &func.name {
                        self.tc_assembler
                            .push_name(tc_delta.index, name.to_string());
                    }

                    if let Some(args) = &func.arguments {
                        self.tc_assembler
                            .push_args(tc_delta.index, args.to_string());
                    }
                }
            }
        }

        // 2. Check for completion
        if let Some(reason) = &choice.finish_reason {
            if reason == "stop" {
                tracing::debug!("Stream finished: finish_reason=stop");
                return Ok(Some(StreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                    usage: last_usage.take(),
                }));
            }

            if reason == "tool_calls" {
                let completed: Vec<ToolCall> = self.tc_assembler.assemble();
                if !completed.is_empty() {
                    tracing::debug!(assembled_tool_calls = ?completed, "Assembled tool calls");
                    return Ok(Some(StreamEvent::ToolCalls(completed)));
                }
            }
        }

        // 3. Finally, process text chunk
        if let Some(content) = choice.delta.content.as_ref()
            && !content.is_empty()
        {
            tracing::debug!(content = %content, "TextChunk");
            return Ok(Some(StreamEvent::TextChunk(content.to_string())));
        }

        Ok(None)
    }
}

#[async_trait]
impl LlmProvider for OpenAiCompatibleProvider {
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

        tracing::debug!(url = %self.base_url, model = %self.model, provider = %self.name, "Sending stream request");

        let response = self
            .client
            .post(&self.base_url)
            .bearer_auth(&self.api_key)
            .json(&payload)
            .send()
            .await?;

        let status = response.status();

        if !status.is_success() {
            let error_body = response.text().await.unwrap_or_default();
            tracing::error!(status = %status, body = %error_body, "OpenRouter streaming API error");
            anyhow::bail!("OpenRouter API error {}: {}", status, error_body);
        }
        Ok(stream_sse(response, OpenAiParser::new()))
    }
}
