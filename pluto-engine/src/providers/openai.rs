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
    /// Why the model stopped, recorded when its `finish_reason` arrives and
    /// reported with `Done` at the end of the stream. Usage rides a *separate,
    /// later* chunk — one with an empty `choices` array — so emitting `Done` on
    /// `finish_reason` would end the stream one chunk before the token counts
    /// arrive, and the context meter would sit at zero all session.
    pending_stop: Option<StopReason>,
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
            pending_stop: None,
        }
    }
}

impl SseStreamParser for OpenAiParser {
    fn parse_event(&mut self, event: eventsource_stream::Event) -> Result<Vec<StreamEvent>> {
        if event.data == "[DONE]" {
            tracing::debug!("Stream finished: [DONE]");
            return Ok(vec![StreamEvent::Done {
                stop_reason: self.pending_stop.take().unwrap_or(StopReason::EndTurn),
                usage: self.last_usage.take(),
            }]);
        }

        let data = event.data;
        if data.is_empty() {
            return Ok(vec![]);
        }
        let stream_chunk: StreamChunk = serde_json::from_str::<StreamChunk>(&data)?;
        if let Some(u) = &stream_chunk.usage {
            self.last_usage = Some(TokenUsage {
                input_tokens: u.prompt_tokens,
                output_tokens: u.completion_tokens,
            });
        }
        let Some(choice) = stream_chunk.choices.first() else {
            return Ok(vec![]);
        };

        let mut events = Vec::new();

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

        // 2. Check for tool_calls completion
        if let Some(reason) = &choice.finish_reason
            && reason == "tool_calls"
        {
            self.pending_stop = Some(StopReason::ToolCalls);
            let completed: Vec<ToolCall> = self.tc_assembler.assemble();
            if !completed.is_empty() {
                tracing::debug!(assembled_tool_calls = ?completed, "Assembled tool calls");
                events.push(StreamEvent::ToolCalls(completed));
            }
        }

        // 3. Process reasoning chunk
        if let Some(reasoning) = choice.delta.reasoning.as_ref()
            && !reasoning.is_empty()
        {
            tracing::debug!(reasoning = %reasoning, "ReasoningChunk");
            events.push(StreamEvent::ReasoningChunk(reasoning.to_string()));
        }

        // 4. Finally, process text chunk
        if let Some(content) = choice.delta.content.as_ref()
            && !content.is_empty()
        {
            tracing::debug!(content = %content, "TextChunk");
            events.push(StreamEvent::TextChunk(content.to_string()));
        }

        // 5. Record why the model stopped. `Done` is deliberately NOT emitted
        // here: it terminates the stream (see `stream_sse`), and the usage
        // chunk still to come is what feeds the context meter. The same
        // deferral the `tool_calls` finish already relied on.
        if let Some(reason) = &choice.finish_reason
            && reason != "tool_calls"
        {
            tracing::debug!(finish_reason = %reason, "Stream finished");
            self.pending_stop = Some(match reason.as_str() {
                "length" => StopReason::MaxTokens,
                _ => StopReason::EndTurn,
            });
        }

        Ok(events)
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
                if !msg.tool_calls.is_empty() {
                    json["tool_calls"] = serde_json::Value::Array(
                        msg.tool_calls
                            .iter()
                            .map(|call| {
                                serde_json::json!({
                                    "id": call.id.as_str(),
                                    "type": "function",
                                    "function": {
                                        "name": call.name,
                                        "arguments": call.args,
                                    }
                                })
                            })
                            .collect(),
                    );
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

#[cfg(test)]
mod tests {
    use super::{OpenAiParser, SseStreamParser, StreamEvent};

    fn event(data: &str) -> eventsource_stream::Event {
        eventsource_stream::Event {
            data: data.to_string(),
            ..Default::default()
        }
    }

    /// The usage chunk arrives AFTER the one carrying `finish_reason`, in a
    /// chunk with no choices at all. `Done` therefore has to wait for `[DONE]`:
    /// emitting it at `finish_reason` ends the stream first and the turn
    /// reports no tokens, leaving the context meter pinned at zero.
    #[test]
    fn done_carries_the_usage_that_arrives_after_the_finish_reason() {
        let mut parser = OpenAiParser::new();
        let mut events = Vec::new();

        events.extend(
            parser
                .parse_event(event(
                    r#"{"choices":[{"index":0,"delta":{"content":"hi"}}]}"#,
                ))
                .unwrap(),
        );
        events.extend(
            parser
                .parse_event(event(
                    r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
                ))
                .unwrap(),
        );
        assert!(
            !events.iter().any(|e| matches!(e, StreamEvent::Done { .. })),
            "finish_reason must not end the stream: {events:?}"
        );

        events.extend(
            parser
                .parse_event(event(
                    r#"{"choices":[],"usage":{"prompt_tokens":1234,"completion_tokens":56,"total_tokens":1290}}"#,
                ))
                .unwrap(),
        );
        events.extend(parser.parse_event(event("[DONE]")).unwrap());

        let usage = events
            .iter()
            .find_map(|e| match e {
                StreamEvent::Done { usage, .. } => Some(usage.clone()),
                _ => None,
            })
            .expect("stream must finish with Done")
            .expect("Done must carry the usage from the trailing chunk");
        assert_eq!(usage.input_tokens, 1234);
        assert_eq!(usage.output_tokens, 56);
    }
}
