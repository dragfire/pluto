use async_trait::async_trait;

use crate::{
    config::ReasoningEffort,
    history::{Message, Role},
    providers::{
        LlmProvider, LlmRequestOptions, ProviderError, Result, SseStreamParser, StopReason,
        StreamEvent, TokenStream, TokenUsage, ToolCall,
        openai_types::{ChunkDelta, ModelCatalog, StreamChunk},
        utils::{ThinkSplitter, ToolCallAssembler, stream_sse},
    },
    registry::Named,
};

pub struct OpenAiCompatibleProvider {
    client: reqwest::Client,
    /// The chat-completions URL, not the API root. Constructors normalize a
    /// configured base URL into one (`providers::chat_completions_url`); this
    /// field was called `base_url`, and the openrouter constructor read that
    /// name literally and posted to the API root.
    endpoint: String,
    model: String,
    api_key: String,
    name: &'static str,
    reasoning_key: Option<String>,
    reasoning_supported: bool,
}

impl OpenAiCompatibleProvider {
    pub fn new(
        client: reqwest::Client,
        endpoint: String,
        model: String,
        api_key: String,
        name: &'static str,
    ) -> Self {
        Self {
            client,
            endpoint,
            model,
            api_key,
            name,
            reasoning_key: None,
            reasoning_supported: false,
        }
    }

    pub fn with_reasoning_key(mut self, reasoning_key: Option<String>) -> Self {
        self.reasoning_key = reasoning_key;
        self
    }

    pub fn with_reasoning_support(mut self, supported: bool) -> Self {
        self.reasoning_supported = supported;
        self
    }

    /// The chat-completions URL this provider posts to.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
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
    /// Separates inline `<think>…</think>` reasoning from visible content, for
    /// the endpoints that inline it instead of using `delta.reasoning`.
    think: ThinkSplitter,
    reasoning_key: Option<String>,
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
            think: ThinkSplitter::new(),
            reasoning_key: None,
        }
    }

    pub fn with_reasoning_key(mut self, reasoning_key: Option<String>) -> Self {
        self.reasoning_key = reasoning_key;
        self
    }

    fn reasoning_text(&self, delta: &ChunkDelta) -> Option<String> {
        let value = delta.reasoning.as_ref().or_else(|| {
            self.reasoning_key
                .as_ref()
                .and_then(|key| delta.extra.get(key))
        })?;
        value_to_text(value)
    }
}

impl SseStreamParser for OpenAiParser {
    fn parse_event(&mut self, event: eventsource_stream::Event) -> Result<Vec<StreamEvent>> {
        if event.data == "[DONE]" {
            tracing::debug!("Stream finished: [DONE]");
            // Anything the splitter is still holding goes out ahead of `Done`,
            // which ends the stream — after it, nothing more is read.
            let mut events = self.think.flush();
            events.push(StreamEvent::Done {
                stop_reason: self.pending_stop.take().unwrap_or(StopReason::EndTurn),
                usage: self.last_usage.take(),
            });
            return Ok(events);
        }

        let data = event.data;
        if data.is_empty() {
            return Ok(vec![]);
        }
        let stream_chunk: StreamChunk =
            serde_json::from_str::<StreamChunk>(&data).map_err(|error| {
                ProviderError::Protocol {
                    provider: "openai-compatible".to_string(),
                    message: error.to_string(),
                }
            })?;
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
        if let Some(reasoning) = self.reasoning_text(&choice.delta)
            && !reasoning.is_empty()
        {
            tracing::debug!(reasoning = %reasoning, "ReasoningChunk");
            events.push(StreamEvent::ReasoningChunk(reasoning));
        }

        // 4. Finally, process text chunk. Routed through the splitter because
        // an endpoint that inlines `<think>…</think>` into content would
        // otherwise print the model's reasoning, tags and all, as prose.
        if let Some(content) = choice.delta.content.as_ref()
            && !content.is_empty()
        {
            tracing::debug!(content = %content, "TextChunk");
            events.extend(self.think.push(content));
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

/// Encode history into the `messages` array of a chat-completions request.
///
/// A free function rather than a closure inside `stream` so it can be tested
/// without a live endpoint. This is the shape a provider rejects the whole
/// request over, and the reasoning replay it does was learned exactly that way.
fn encode_messages(history: &[Message]) -> Vec<serde_json::Value> {
    let thinking_session = history.iter().any(|msg| msg.reasoning.is_some());
    history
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
            // Replayed under both spellings the family uses. A model in
            // thinking mode is sent its own reasoning back with the turn it
            // belongs to — DeepSeek rejects the whole request without it, and
            // an endpoint that does not know the field ignores it.
            //
            // Once any turn in the history carries reasoning the session is
            // established as thinking-mode, and DeepSeek then demands the key on
            // *every* assistant message. It emits no reasoning on some
            // tool-call-only turns, so those are sent back as `""` rather than
            // omitted: one bare assistant row anywhere in the replayed window
            // 400s the session for good ("the `reasoning_content` in the
            // thinking mode must be passed back to the API"), fine for a while
            // and then never again. A history with no reasoning anywhere still
            // sends no key at all — an empty string is itself a claim about a
            // thinking turn, and a provider that never thinks must never see it.
            if let Some(reasoning) = &msg.reasoning {
                json["reasoning"] = serde_json::json!(reasoning);
                json["reasoning_content"] = serde_json::json!(reasoning);
            } else if thinking_session && matches!(msg.role, Role::Assistant) {
                json["reasoning"] = serde_json::json!("");
                json["reasoning_content"] = serde_json::json!("");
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
        .collect()
}

#[async_trait]
impl LlmProvider for OpenAiCompatibleProvider {
    async fn stream(
        &self,
        history: &[Message],
        tools: &[serde_json::Value],
        options: LlmRequestOptions,
    ) -> Result<TokenStream> {
        let messages = encode_messages(history);

        let mut payload = serde_json::json!({
            "model": self.model,
            "messages": messages,
            "stream": true,
            "stream_options": {
                "include_usage": true
            }
        });

        apply_reasoning_options(&mut payload, self.name, self.reasoning_supported, options);

        if !tools.is_empty() {
            payload["tools"] = serde_json::json!(tools);
            payload["tool_choice"] = serde_json::json!("auto");
            // Sent explicitly rather than left to the default. OpenAI's own
            // default is true, but "OpenAI-compatible" is a wide family — local
            // servers and proxies commonly default it to false, and a false
            // here serializes the whole session one call per turn, which is the
            // cost the batching machinery exists to avoid.
            payload["parallel_tool_calls"] = serde_json::json!(true);
        }

        tracing::debug!(url = %self.endpoint, model = %self.model, provider = %self.name, "Sending stream request");

        let response = self
            .client
            .post(&self.endpoint)
            .bearer_auth(&self.api_key)
            .json(&payload)
            .send()
            .await
            .map_err(|source| ProviderError::Transport {
                provider: self.name.to_string(),
                source,
            })?;

        let status = response.status();

        if !status.is_success() {
            let error_body = response
                .text()
                .await
                .map_err(|source| ProviderError::Transport {
                    provider: self.name.to_string(),
                    source,
                })?;
            tracing::error!(status = %status, body = %error_body, "OpenRouter streaming API error");
            if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                return Err(ProviderError::RateLimited {
                    provider: self.name.to_string(),
                    retry_after: String::new(),
                });
            }
            return Err(ProviderError::Http {
                provider: self.name.to_string(),
                status: status.as_u16(),
                body: error_body,
            });
        }
        Ok(stream_sse(
            response,
            OpenAiParser::new().with_reasoning_key(self.reasoning_key.clone()),
        ))
    }

    /// Read the context length out of the endpoint's own model catalog.
    ///
    /// OpenRouter publishes one per model and another for the endpoint it
    /// routes to; the routed number wins, since it is the one that will
    /// actually reject a request. Plain OpenAI-compatible servers list models
    /// without any size at all, which reads back as `None` — the catalog struct
    /// is deliberately permissive so both shapes parse.
    ///
    /// Every failure is `None`. A context meter is not worth failing a launch
    /// over, and the caller has a configured value to fall back to.
    async fn context_length(&self) -> Option<u32> {
        let response = self
            .client
            .get(models_url(&self.endpoint))
            .bearer_auth(&self.api_key)
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            tracing::debug!(status = %response.status(), "model catalog unavailable");
            return None;
        }
        let catalog: ModelCatalog = response.json().await.ok()?;
        let entry = catalog.data.iter().find(|entry| entry.id == self.model)?;
        entry
            .top_provider
            .as_ref()
            .and_then(|provider| provider.context_length)
            .or(entry.context_length)
    }
}

fn apply_reasoning_options(
    payload: &mut serde_json::Value,
    provider_name: &str,
    reasoning_supported: bool,
    options: LlmRequestOptions,
) {
    if !reasoning_supported {
        return;
    }
    let effort = options
        .reasoning_effort
        .map_or("none", ReasoningEffort::as_str);
    if provider_name == "openrouter" {
        payload["reasoning"] = serde_json::json!({ "effort": effort });
    } else {
        payload["reasoning_effort"] = serde_json::json!(effort);
    }
}

fn value_to_text(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(text) => Some(text.clone()),
        serde_json::Value::Array(values) => {
            let text = values.iter().filter_map(value_to_text).collect::<String>();
            (!text.is_empty()).then_some(text)
        }
        serde_json::Value::Object(object) => object
            .get("text")
            .and_then(value_to_text)
            .or_else(|| object.get("reasoning").and_then(value_to_text)),
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => None,
    }
}

/// The catalog URL beside a chat-completions URL: `.../v1/chat/completions`
/// becomes `.../v1/models`. Providers are configured by their completions
/// endpoint, and this is the sibling every OpenAI-compatible server exposes.
fn models_url(base_url: &str) -> String {
    let root = base_url
        .trim_end_matches('/')
        .strip_suffix("/chat/completions")
        .unwrap_or_else(|| base_url.trim_end_matches('/'));
    format!("{root}/models")
}

#[cfg(test)]
mod tests {
    use super::{
        Message, OpenAiParser, Role, SseStreamParser, StreamEvent, apply_reasoning_options,
        encode_messages, models_url,
    };
    use crate::config::ReasoningEffort;
    use crate::providers::LlmRequestOptions;

    fn message(role: Role, content: &str, reasoning: Option<&str>) -> Message {
        Message {
            role,
            content: content.to_string(),
            tool_call_id: None,
            tool_calls: Vec::new(),
            reasoning: reasoning.map(str::to_string),
            tool_status: None,
        }
    }

    /// A thinking-mode model is sent its own reasoning back with the turn it
    /// belongs to. Without this DeepSeek fails the whole request: "the
    /// `reasoning_content` in the thinking mode must be passed back to the API".
    #[test]
    fn assistant_reasoning_is_replayed_and_never_invented() {
        let encoded = encode_messages(&[
            message(Role::User, "find it", None),
            message(Role::Assistant, "found it", Some("weighing it")),
        ]);
        // Both spellings: the family is split between them, and an endpoint
        // that knows neither ignores the field.
        assert_eq!(encoded[1]["reasoning"], "weighing it");
        assert_eq!(encoded[1]["reasoning_content"], "weighing it");

        // A turn with no reasoning carries no key at all — an empty string is
        // itself a claim about a thinking turn.
        assert!(encoded[0].get("reasoning").is_none());
        assert!(encoded[0].get("reasoning_content").is_none());
    }

    /// A thinking model does not think on every turn — 9 of 51 assistant rows
    /// in the session that first hit this were tool-call-only with no reasoning.
    /// DeepSeek still wants the key on them, and one bare row anywhere in the
    /// window 400s every later request in the session.
    #[test]
    fn an_established_thinking_session_sends_empty_reasoning_on_the_turns_without_any() {
        let encoded = encode_messages(&[
            message(Role::User, "find it", None),
            message(Role::Assistant, "thinking about it", Some("weighing it")),
            message(Role::Assistant, "", None),
        ]);
        assert_eq!(encoded[2]["reasoning"], "");
        assert_eq!(encoded[2]["reasoning_content"], "");
        // Only the assistant speaks reasoning. The user's own turn carrying the
        // field would assert the person had thought in the model's sense.
        assert!(encoded[0].get("reasoning").is_none());
        assert!(encoded[0].get("reasoning_content").is_none());
    }

    /// The fallback is self-limiting: a provider that never returns reasoning
    /// never sees the field, so OpenAI, local servers, and non-thinking models
    /// are not handed a claim that the turn was a thinking one.
    #[test]
    fn a_session_that_never_produced_reasoning_sends_no_reasoning_key_at_all() {
        let encoded = encode_messages(&[
            message(Role::Assistant, "found it", None),
            message(Role::User, "again", None),
            message(Role::Assistant, "found it again", None),
        ]);
        for msg in &encoded {
            assert!(msg.get("reasoning").is_none());
            assert!(msg.get("reasoning_content").is_none());
        }
    }

    /// Providers are configured by their completions endpoint; the catalog is
    /// its sibling, whatever host it lives on.
    #[test]
    fn catalog_url_sits_beside_the_completions_endpoint() {
        assert_eq!(
            models_url("https://openrouter.ai/api/v1/chat/completions"),
            "https://openrouter.ai/api/v1/models"
        );
        assert_eq!(
            models_url("http://localhost:1234/v1/chat/completions/"),
            "http://localhost:1234/v1/models"
        );
        // Already a root: left alone rather than mangled.
        assert_eq!(
            models_url("http://localhost:1234/v1"),
            "http://localhost:1234/v1/models"
        );
    }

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

    #[test]
    fn configured_reasoning_key_is_extracted_from_compatible_streams() {
        let mut parser =
            OpenAiParser::new().with_reasoning_key(Some("reasoning_details".to_string()));
        let events = parser
            .parse_event(event(
                r#"{"choices":[{"index":0,"delta":{"reasoning_details":"pondering"}}]}"#,
            ))
            .unwrap();
        assert!(matches!(
            events.as_slice(),
            [StreamEvent::ReasoningChunk(text)] if text == "pondering"
        ));
    }

    #[test]
    fn reasoning_effort_uses_the_provider_wire_format_and_off_is_explicit() {
        let mut openrouter = serde_json::json!({});
        apply_reasoning_options(
            &mut openrouter,
            "openrouter",
            true,
            LlmRequestOptions {
                reasoning_effort: Some(ReasoningEffort::High),
            },
        );
        assert_eq!(
            openrouter,
            serde_json::json!({ "reasoning": { "effort": "high" } })
        );

        let mut openai = serde_json::json!({});
        apply_reasoning_options(
            &mut openai,
            "openai-compatible",
            true,
            LlmRequestOptions::default(),
        );
        assert_eq!(openai, serde_json::json!({ "reasoning_effort": "none" }));

        let mut ordinary = serde_json::json!({});
        apply_reasoning_options(
            &mut ordinary,
            "openai-compatible",
            false,
            LlmRequestOptions::default(),
        );
        assert_eq!(ordinary, serde_json::json!({}));
    }
}
