use async_trait::async_trait;

use crate::{
    config::{ExtraBodyTable, ReasoningEffort, ReasoningStyle},
    credentials::SecretString,
    history::{Message, Role},
    providers::{
        LlmProvider, LlmRequestOptions, ProviderError, Result, SseStreamParser, StopReason,
        StreamEvent, TokenStream, TokenUsage, ToolCall, ToolCallDraft,
        openai_types::{ChunkDelta, StreamChunk},
        utils::{ThinkSplitter, ToolCallAssembler, stream_sse},
    },
    registry::Named,
};

/// Top-level request fields controlled by this adapter.
///
/// The conditional ones are reserved too: `tools` is only sent when the model
/// accepts them and `reasoning` only when an effort is selected, but a user
/// who wrote either into `extra_body` would be overriding a decision made per
/// request, not adding a field.
const COMPUTED_REQUEST_FIELDS: [&str; 10] = [
    "model",
    "messages",
    "stream",
    "stream_options",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "reasoning",
    "reasoning_effort",
    "max_tokens",
];

/// An `extra_body` that names fields Pluto controls. Typed, and reported with
/// every offending key at once, so one edit fixes the file.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ExtraBodyError {
    #[error(
        "extra_body may not set {}: Pluto controls these fields (reserved: {})",
        .keys.join(", "),
        COMPUTED_REQUEST_FIELDS.join(", ")
    )]
    ReservedKeys { keys: Vec<String> },
}

/// Extra request fields, validated against [`COMPUTED_REQUEST_FIELDS`].
///
/// Constructible only through `TryFrom`, so a table that overrides a computed
/// field cannot reach [`OpenAiCompatibleProvider`].
///
/// `Debug` prints keys only, for the reason given on [`ExtraBodyTable`].
#[derive(Clone, PartialEq, Eq)]
pub struct ExtraBody(serde_json::Map<String, serde_json::Value>);

impl TryFrom<&ExtraBodyTable> for ExtraBody {
    type Error = ExtraBodyError;

    fn try_from(table: &ExtraBodyTable) -> std::result::Result<Self, Self::Error> {
        // Sorted: map iteration order depends on which `serde_json` features
        // the build unified, and an error message should not.
        let mut reserved: Vec<String> = table
            .as_map()
            .keys()
            .filter(|key| COMPUTED_REQUEST_FIELDS.contains(&key.as_str()))
            .cloned()
            .collect();
        reserved.sort();
        if reserved.is_empty() {
            Ok(Self(table.as_map().clone()))
        } else {
            Err(ExtraBodyError::ReservedKeys { keys: reserved })
        }
    }
}

impl std::fmt::Debug for ExtraBody {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExtraBody")
            .field("keys", &self.0.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl ExtraBody {
    /// Add these fields to `payload`. A field the payload already carries is
    /// kept: validation makes a collision impossible, and if it ever were not,
    /// what Pluto computed must win over what the config says.
    fn merge_into(&self, payload: &mut serde_json::Value) {
        if let Some(object) = payload.as_object_mut() {
            for (key, value) in &self.0 {
                object.entry(key.clone()).or_insert_with(|| value.clone());
            }
        }
    }
}

#[derive(Debug)]
pub struct OpenAiCompatibleProvider {
    client: reqwest::Client,
    /// The chat-completions URL, not the API root. Constructors normalize a
    /// configured base URL into one (`providers::chat_completions_url`); this
    /// field was called `base_url`, and the openrouter constructor read that
    /// name literally and posted to the API root.
    endpoint: String,
    model: String,
    api_key: SecretString,
    name: &'static str,
    reasoning_key: Option<String>,
    /// How this *model* wants its reasoning level expressed, or that it wants
    /// none. Replaces a `reasoning_supported` flag plus a `name == "openrouter"`
    /// comparison at request time: the endpoint does not decide the spelling,
    /// the model does, and one endpoint serves models of both shapes.
    reasoning_style: ReasoningStyle,
    summary_effort_levels: Option<Vec<ReasoningEffort>>,
    summary_reasoning_effort: Option<ReasoningEffort>,
    supports_tools: bool,
    opencode_session_header: bool,
    extra_body: Option<ExtraBody>,
}

impl OpenAiCompatibleProvider {
    pub fn new(
        client: reqwest::Client,
        endpoint: String,
        model: String,
        api_key: SecretString,
        name: &'static str,
    ) -> Self {
        Self {
            client,
            endpoint,
            model,
            api_key,
            name,
            reasoning_key: None,
            reasoning_style: ReasoningStyle::None,
            summary_effort_levels: None,
            summary_reasoning_effort: None,
            supports_tools: true,
            opencode_session_header: false,
            extra_body: None,
        }
    }

    /// Merge `extra_body` into every request this provider sends.
    pub fn with_extra_body(mut self, extra_body: ExtraBody) -> Self {
        self.extra_body = Some(extra_body);
        self
    }

    pub fn with_reasoning_key(mut self, reasoning_key: Option<String>) -> Self {
        self.reasoning_key = reasoning_key;
        self
    }

    pub fn with_reasoning_style(mut self, style: ReasoningStyle) -> Self {
        self.reasoning_style = style;
        self.summary_reasoning_effort = self
            .summary_effort_levels
            .as_deref()
            .and_then(|efforts| self.select_summary_reasoning_effort(efforts));
        self
    }

    pub(crate) fn with_summary_reasoning_effort(
        mut self,
        supported_efforts: &[ReasoningEffort],
    ) -> Self {
        self.summary_effort_levels = Some(supported_efforts.to_vec());
        self.summary_reasoning_effort = self.select_summary_reasoning_effort(supported_efforts);
        self
    }

    fn select_summary_reasoning_effort(
        &self,
        supported_efforts: &[ReasoningEffort],
    ) -> Option<ReasoningEffort> {
        match self.reasoning_style {
            ReasoningStyle::None => None,
            ReasoningStyle::Flat | ReasoningStyle::Nested => {
                Some(match supported_efforts.iter().copied().min() {
                    Some(effort) => effort,
                    None => {
                        tracing::warn!(
                            provider = self.name,
                            model = self.model,
                            "model supports selectable reasoning but does not list its levels; using low for summaries"
                        );
                        ReasoningEffort::Low
                    }
                })
            }
        }
    }

    pub fn with_tool_support(mut self, supported: bool) -> Self {
        self.supports_tools = supported;
        self
    }

    pub(crate) fn with_opencode_session_header(mut self) -> Self {
        self.opencode_session_header = true;
        self
    }

    /// The chat-completions URL this provider posts to.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// The JSON body of one chat-completions request.
    ///
    /// `extra_body` is merged last and never overrides: see
    /// [`ExtraBody::merge_into`].
    fn request_payload(
        &self,
        history: &[Message],
        tools: &[serde_json::Value],
        options: LlmRequestOptions,
    ) -> serde_json::Value {
        let mut payload = serde_json::json!({
            "model": self.model,
            "messages": encode_messages(history),
            "stream": true,
            "stream_options": {
                "include_usage": true
            }
        });

        apply_reasoning_options(&mut payload, self.reasoning_style, &options);

        if let Some(limit) = options.max_output_tokens {
            payload["max_tokens"] = serde_json::json!(limit);
        }

        if !tools.is_empty() && self.supports_tools {
            payload["tools"] = serde_json::json!(tools);
            payload["tool_choice"] = serde_json::json!("auto");
            // Sent explicitly rather than left to the default. OpenAI's own
            // default is true, but "OpenAI-compatible" is a wide family — local
            // servers and proxies commonly default it to false, and a false
            // here serializes the whole session one call per turn, which is the
            // cost the batching machinery exists to avoid.
            payload["parallel_tool_calls"] = serde_json::json!(true);
        }

        if let Some(extra_body) = &self.extra_body {
            extra_body.merge_into(&mut payload);
        }
        payload
    }
}

impl Named for OpenAiCompatibleProvider {
    fn name(&self) -> &'static str {
        self.name
    }
}

#[derive(Debug)]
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
        let configured = self
            .reasoning_key
            .as_ref()
            .and_then(|key| delta.extra.get(key));
        delta
            .reasoning
            .as_ref()
            .into_iter()
            .chain(delta.reasoning_content.as_ref())
            .chain(configured)
            .find_map(|value| value_to_text(value).filter(|text| !text.is_empty()))
    }
}

/// The message inside an upstream error frame, if this is one.
///
/// A *non-null* top-level `error` member is the whole test, and the presence
/// of `choices` beside it is not an exemption. OpenRouter's documented
/// "errors after the response is committed mid-stream" frame carries both,
/// with `finish_reason: "error"`, so requiring the absence of `choices`
/// handed exactly that failure back as a successful empty answer.
///
/// `"error": null` *is* exempt: several endpoints stamp the key on every
/// chunk, and a present-but-null envelope is a schema artifact rather than a
/// report of anything. Should a vendor be found that puts something
/// meaningful under an innocuous `error` key, the exception belongs here,
/// named and verified — not restored as a blanket pass for every chunk that
/// happens to carry choices.
fn stream_error_message(data: &str) -> Option<String> {
    let value = serde_json::from_str::<serde_json::Value>(data).ok()?;
    let error = value.as_object()?.get("error")?;
    if error.is_null() {
        return None;
    }
    let message = error
        .get("message")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| error.to_string());
    Some(format!(
        "the provider reported an error mid-stream: {message}"
    ))
}

impl SseStreamParser for OpenAiParser {
    /// A closed connection is a completion only when the model already said
    /// why it stopped.
    ///
    /// Some endpoints legitimately omit `[DONE]`; none omit `finish_reason`
    /// as well. Without either, the stream was interrupted, and reporting it
    /// as a finished turn made a dropped connection indistinguishable from a
    /// short answer.
    fn on_eof(&mut self) -> Result<Vec<StreamEvent>> {
        let Some(stop_reason) = self.pending_stop.take() else {
            return Err(ProviderError::TransportMessage {
                provider: "openai-compatible".to_string(),
                message: "the stream ended before the model finished responding".to_string(),
            });
        };
        let mut events = self.think.flush();
        events.push(StreamEvent::Done {
            stop_reason,
            usage: self.last_usage.take(),
        });
        Ok(events)
    }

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
        // Before the chunk shape: every field of `StreamChunk` defaults, so an
        // upstream `{"error": {...}}` frame decoded as an empty chunk, produced
        // no events, and reached the caller as a successful empty answer.
        if let Some(message) = stream_error_message(&data) {
            return Err(ProviderError::Protocol {
                provider: "openai-compatible".to_string(),
                message,
            });
        }
        let stream_chunk: StreamChunk =
            serde_json::from_str::<StreamChunk>(&data).map_err(|error| {
                ProviderError::Protocol {
                    provider: "openai-compatible".to_string(),
                    message: error.to_string(),
                }
            })?;
        if let Some(u) = &stream_chunk.usage {
            let details = u.prompt_tokens_details.unwrap_or_default();
            self.last_usage = Some(TokenUsage {
                input_tokens: u.prompt_tokens,
                output_tokens: u.completion_tokens,
                cached_input_tokens: details.cached_tokens,
                cache_write_tokens: details.cache_write_tokens,
            });
        }
        let Some(choice) = stream_chunk.choices.first() else {
            return Ok(vec![]);
        };

        // `error` is a reason the turn did *not* finish, but the reason mapping
        // in step 5 has a catch-all that turned it into `EndTurn` — which
        // `on_eof` then accepts as proof the model was done. OpenRouter sets it
        // on a committed stream that failed, and not always beside a top-level
        // error envelope for the check above to have caught.
        //
        // Ahead of the delta rather than in step 5 so it behaves like that
        // envelope check: the failing frame is not half-processed first. Text
        // from earlier frames has already been emitted and is unaffected.
        if choice.finish_reason.as_deref() == Some("error") {
            return Err(ProviderError::Protocol {
                provider: "openai-compatible".to_string(),
                message: "the provider ended the stream with finish_reason \"error\"".to_string(),
            });
        }

        let mut events = Vec::new();

        // 1. Process tool calls first
        if let Some(tc_deltas) = &choice.delta.tool_calls {
            for tc_delta in tc_deltas {
                let mut changed = false;
                if let Some(id) = &tc_delta.id {
                    self.tc_assembler.push_id(tc_delta.index, id.clone());
                }

                if let Some(func) = &tc_delta.function {
                    if let Some(name) = &func.name {
                        self.tc_assembler
                            .push_name(tc_delta.index, name.to_string());
                        changed = true;
                    }

                    if let Some(args) = &func.arguments {
                        self.tc_assembler
                            .push_args(tc_delta.index, args.to_string())?;
                        changed = true;
                    }
                }

                // Arguments frequently contain an entire generated file.
                // Surface the assembled name and how much has arrived as a
                // provider-neutral liveness signal; the raw arguments must
                // remain private until a complete `ToolCalls` event reaches the
                // execution boundary. See `ToolCallDraft::args_bytes` for why
                // the size, alone, is allowed out early.
                if changed && let Some(name) = self.tc_assembler.name(tc_delta.index) {
                    let name = name.to_string();
                    events.push(StreamEvent::ToolCallDraft(ToolCallDraft {
                        index: tc_delta.index,
                        name,
                        args_bytes: self.tc_assembler.args_len(tc_delta.index),
                    }));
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
                if crate::providers::payload_logging_enabled() {
                    tracing::debug!(assembled_tool_calls = ?completed, "assembled tool calls");
                } else {
                    tracing::debug!(
                        count = completed.len(),
                        names = ?completed.iter().map(|call| call.name.as_str()).collect::<Vec<_>>(),
                        "assembled tool calls"
                    );
                }
                events.push(StreamEvent::ToolCalls(completed));
            }
        }

        // 3. Process reasoning chunk
        if let Some(reasoning) = self.reasoning_text(&choice.delta)
            && !reasoning.is_empty()
        {
            if crate::providers::payload_logging_enabled() {
                tracing::debug!(reasoning = %reasoning, "reasoning chunk");
            } else {
                tracing::trace!(bytes = reasoning.len(), "reasoning chunk");
            }
            events.push(StreamEvent::ReasoningChunk(reasoning));
        }

        // 4. Finally, process text chunk. Routed through the splitter because
        // an endpoint that inlines `<think>…</think>` into content would
        // otherwise print the model's reasoning, tags and all, as prose.
        if let Some(content) = choice.delta.content.as_ref()
            && !content.is_empty()
        {
            if crate::providers::payload_logging_enabled() {
                tracing::debug!(content = %content, "text chunk");
            } else {
                tracing::trace!(bytes = content.len(), "text chunk");
            }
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
                                    "arguments": call.args.wire(),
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
    fn summary_reasoning_effort(&self) -> Option<ReasoningEffort> {
        self.summary_reasoning_effort
    }

    async fn stream(
        &self,
        history: &[Message],
        tools: &[serde_json::Value],
        options: LlmRequestOptions,
    ) -> Result<TokenStream> {
        let conversation_id = options
            .conversation_id
            .as_deref()
            .filter(|conversation_id| !conversation_id.is_empty())
            .map(str::to_string);
        if self.opencode_session_header && conversation_id.is_none() {
            return Err(ProviderError::Configuration {
                provider: self.name.to_string(),
                message: "OpenCode Go requests need a conversation id".to_string(),
            });
        }
        let payload = self.request_payload(history, tools, options);

        tracing::debug!(
            endpoint = %loggable_origin(&self.endpoint),
            model = %self.model,
            provider = %self.name,
            "Sending stream request"
        );

        let mut request = self
            .client
            .post(&self.endpoint)
            .bearer_auth(self.api_key.expose())
            .json(&payload);
        if self.opencode_session_header
            && let Some(conversation_id) = conversation_id.as_deref()
        {
            request = request
                .header(
                    reqwest::header::USER_AGENT,
                    concat!("pluto/", env!("CARGO_PKG_VERSION")),
                )
                .header("x-opencode-session", conversation_id);
        }
        let response = request
            .send()
            .await
            .map_err(|source| ProviderError::Transport {
                provider: self.name.to_string(),
                source,
            })?;

        let status = response.status();

        if !status.is_success() {
            // Bounded: the body is read for one sentence a person can act on,
            // and a rejection page can be arbitrarily large.
            let error_body = bounded_body(response, crate::providers::limits::ERROR_BODY_BYTES)
                .await
                .map_err(|source| ProviderError::Transport {
                    provider: self.name.to_string(),
                    source,
                })?;
            // Tagged with the provider rather than hard-coded to "OpenRouter":
            // this path runs for every OpenAI-compatible endpoint, and the log
            // line named the wrong one for all but one of them.
            // The body reaches the user through `rejection` either way; what
            // this decides is whether the log keeps a copy of a page that may
            // echo the request.
            if crate::providers::payload_logging_enabled() {
                tracing::error!(
                    provider = %self.name,
                    model = %self.model,
                    status = %status,
                    body = %error_body,
                    "streaming API error"
                );
            } else {
                tracing::error!(
                    provider = %self.name,
                    model = %self.model,
                    status = %status,
                    body_bytes = error_body.len(),
                    "streaming API error"
                );
            }
            if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                return Err(ProviderError::RateLimited {
                    provider: self.name.to_string(),
                    retry_after: String::new(),
                });
            }
            return Err(rejection(self.name, status.as_u16(), &error_body));
        }
        // A 200 is not proof of a stream: a misdirected base URL, a captive
        // portal, or a proxy error page answers 200 with HTML, which the SSE
        // parser reads as zero events.
        //
        // Only HTML is rejected, not everything that is not
        // `text/event-stream`: local OpenAI-compatible servers are casual
        // about the header, and a stream that never finishes is already caught
        // by `OpenAiParser::on_eof`. What this adds is a message naming the
        // actual mistake.
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        if content_type.starts_with("text/html") || content_type.starts_with("application/xhtml") {
            return Err(ProviderError::Protocol {
                provider: self.name.to_string(),
                message: format!("expected an event stream and got {content_type}; check base_url"),
            });
        }
        Ok(stream_sse(
            response,
            OpenAiParser::new().with_reasoning_key(self.reasoning_key.clone()),
        ))
    }
}

/// An endpoint reduced to `scheme://host[:port]`, safe to log.
///
/// A configured `base_url` is user-supplied and can carry a credential in its
/// userinfo, its path or its query; any of those would land in a retained log.
/// The origin says which server was dialed, which is all a report needs. An
/// unparseable endpoint is named as such rather than echoed.
fn loggable_origin(endpoint: &str) -> String {
    reqwest::Url::parse(endpoint)
        .ok()
        .filter(|url| url.has_host())
        .map_or_else(
            || "<unparseable endpoint>".to_string(),
            |url| url.origin().ascii_serialization(),
        )
}

/// Read at most `limit` bytes of a response body as text.
///
/// `Response::text` buffers whatever arrives; these bodies are read for a
/// message or a catalog and must not be able to exhaust memory first. Bytes
/// past the limit are dropped, since a message that long is already unusable.
pub(crate) async fn bounded_body(
    response: reqwest::Response,
    limit: usize,
) -> reqwest::Result<String> {
    use futures::StreamExt;

    let stream = response.bytes_stream();
    let mut body = Vec::new();
    futures::pin_mut!(stream);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        let room = limit.saturating_sub(body.len());
        if room == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..chunk.len().min(room)]);
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// Read a rejection body for the one sentence a person can act on.
///
/// OpenAI-compatible endpoints answer `{"error": {"message": ...}}`, but not
/// all of them do — a misdirected base URL famously answers an HTML page. Both
/// have to produce something legible, because this string is what the
/// transcript shows.
fn rejection(provider: &str, status: u16, body: &str) -> ProviderError {
    let message = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|parsed| {
            parsed
                .get("error")
                .and_then(|error| error.get("message"))
                .or_else(|| parsed.get("message"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| summarize_opaque_body(body));

    ProviderError::Rejected {
        provider: provider.to_string(),
        status,
        hint: hint_for(status, &message).map_or_else(String::new, |hint| format!(" — {hint}")),
        message,
    }
}

/// Longest body excerpt worth putting in a transcript line. Past this it stops
/// being a message and becomes a wall the real content is lost behind.
const MAX_OPAQUE_BODY: usize = 200;

fn summarize_opaque_body(body: &str) -> String {
    let text = body.trim();
    if text.is_empty() {
        return "the endpoint returned no message".to_string();
    }
    // Collapse markup and newlines: an HTML error page is one long line of
    // tags around a handful of useful words, and the words are what matters.
    let flattened = text
        .split(['<', '>'])
        .map(str::trim)
        .filter(|fragment| !fragment.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let flattened = if flattened.is_empty() {
        text
    } else {
        &flattened
    };
    match flattened.char_indices().nth(MAX_OPAQUE_BODY) {
        Some((index, _)) => format!("{}…", &flattened[..index]),
        None => flattened.to_string(),
    }
}

/// The remedy for a rejection Pluto recognizes.
///
/// Deliberately narrow. A hint that fires on the wrong error is worse than no
/// hint: it sends the user to edit a catalog that was never the problem.
fn hint_for(status: u16, message: &str) -> Option<&'static str> {
    if status != 400 {
        return None;
    }
    let lowered = message.to_ascii_lowercase();
    let stale_model = lowered.contains("model")
        && (lowered.contains("not a valid")
            || lowered.contains("not found")
            || lowered.contains("does not exist")
            || lowered.contains("unknown"));
    let stale_parameter = lowered.contains("reasoning")
        || lowered.contains("unrecognized request argument")
        || lowered.contains("unsupported parameter");
    if stale_model {
        Some("this model id is not one the endpoint serves; run `pluto models sync`")
    } else if stale_parameter {
        Some(
            "the request carried a parameter this model rejects; run `pluto models sync` to refresh its capabilities",
        )
    } else {
        None
    }
}

/// Add the reasoning parameter, in the spelling this model accepts — or add
/// nothing at all.
///
/// Two rules, each of which is a 400 from a real endpoint when broken:
///
/// * A model with [`ReasoningStyle::None`] gets no reasoning key. The decision
///   has to come from the model, not the provider name: a large minority of
///   OpenRouter's tool-capable models take no reasoning parameter at all, so
///   deciding per provider keeps sending one after a mid-session switch to a
///   non-reasoning model.
/// * No selected effort means the key is *omitted*, never sent as the string
///   `"none"`. Endpoints that accept only `low|medium|high` reject `"none"`
///   outright, and "no preference" is not a level — it is the absence of one.
fn apply_reasoning_options(
    payload: &mut serde_json::Value,
    style: ReasoningStyle,
    options: &LlmRequestOptions,
) {
    let Some(effort) = options.reasoning_effort.map(ReasoningEffort::as_str) else {
        return;
    };
    match style {
        ReasoningStyle::None => {}
        ReasoningStyle::Nested => payload["reasoning"] = serde_json::json!({ "effort": effort }),
        ReasoningStyle::Flat => payload["reasoning_effort"] = serde_json::json!(effort),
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
///
/// Shared with the model-sync sources rather than reimplemented there, because
/// `base_url` may be written either as the API root or as the completions URL
/// (see [`super::chat_completions_url`]) and both must reach the same catalog.
pub(crate) fn models_url(base_url: &str) -> String {
    let root = base_url
        .trim_end_matches('/')
        .strip_suffix("/chat/completions")
        .unwrap_or_else(|| base_url.trim_end_matches('/'));
    format!("{root}/models")
}

#[cfg(test)]
mod tests {
    use super::{
        ExtraBody, ExtraBodyError, Message, OpenAiCompatibleProvider, OpenAiParser, Role,
        SseStreamParser, StreamEvent, apply_reasoning_options, encode_messages, models_url,
        rejection,
    };
    use crate::config::{ExtraBodyTable, ModelDescriptor, ReasoningEffort, ReasoningStyle};
    use crate::credentials::SecretString;
    use crate::providers::{LlmProvider, LlmRequestOptions, ToolCallDraft};

    #[test]
    fn summary_effort_uses_lowest_advertised_and_falls_back_only_for_reasoning_models() {
        let make_provider = |style| {
            OpenAiCompatibleProvider::new(
                reqwest::Client::new(),
                "http://localhost/chat/completions".to_string(),
                "model".to_string(),
                crate::credentials::SecretString::from("key"),
                "test",
            )
            .with_reasoning_style(style)
        };

        let listed = make_provider(ReasoningStyle::Flat).with_summary_reasoning_effort(&[
            ReasoningEffort::High,
            ReasoningEffort::Low,
            ReasoningEffort::Minimal,
        ]);
        assert_eq!(
            listed.summary_reasoning_effort(),
            Some(ReasoningEffort::Minimal)
        );

        let missing = make_provider(ReasoningStyle::Nested).with_summary_reasoning_effort(&[]);
        assert_eq!(
            missing.summary_reasoning_effort(),
            Some(ReasoningEffort::Low)
        );

        let ordinary = make_provider(ReasoningStyle::None)
            .with_summary_reasoning_effort(&[ReasoningEffort::High]);
        assert_eq!(ordinary.summary_reasoning_effort(), None);

        let reordered = OpenAiCompatibleProvider::new(
            reqwest::Client::new(),
            "http://localhost/chat/completions".to_string(),
            "model".to_string(),
            crate::credentials::SecretString::from("key"),
            "test",
        )
        .with_summary_reasoning_effort(&[ReasoningEffort::High, ReasoningEffort::Low])
        .with_reasoning_style(ReasoningStyle::Flat);
        assert_eq!(
            reordered.summary_reasoning_effort(),
            Some(ReasoningEffort::Low)
        );
    }

    #[tokio::test]
    async fn summary_wire_request_uses_supported_low_effort_without_changing_normal_request() {
        use std::sync::Arc;
        use std::time::Duration;

        use futures::StreamExt;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let summary =
            "## Current work\nThe task, decisions, and remaining work are preserved. ".repeat(6);
        let summary_chunk = serde_json::json!({
            "choices": [{
                "index": 0,
                "delta": {"content": summary},
                "finish_reason": null
            }]
        });
        let done_chunk = serde_json::json!({
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
        });
        let response = format!(
            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            summary_chunk, done_chunk,
        );
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(response, "text/event-stream"))
            .expect(4)
            .mount(&server)
            .await;

        let make_provider = |model: &str, style, support_efforts| {
            let descriptor = ModelDescriptor {
                wire_model: model.to_string(),
                reasoning_style: style,
                support_efforts,
                ..ModelDescriptor::default()
            };
            Arc::new(crate::providers::openai_compatible_for_model(
                reqwest::Client::new(),
                &format!("{}/v1", server.uri()),
                crate::credentials::SecretString::from("key"),
                "mock",
                &descriptor,
            ))
        };
        let provider = make_provider(
            "deepseek/model",
            ReasoningStyle::Flat,
            vec![ReasoningEffort::High, ReasoningEffort::Low],
        );
        let compactor = crate::agent::ModelCompactor::new(
            Arc::clone(&provider) as Arc<dyn LlmProvider>,
            Duration::from_secs(1),
        );
        let outcome = compactor
            .compact(crate::agent::CompactionRequest {
                session_id: "session-summary".to_string(),
                covered: vec![message(Role::User, "Continue the task", None)],
            })
            .await
            .expect("the mock summary completes");
        assert_eq!(outcome.stop_reason, crate::providers::StopReason::EndTurn);

        let mut normal = provider
            .stream(
                &[message(Role::User, "Answer the user", None)],
                &[],
                LlmRequestOptions::default(),
            )
            .await
            .expect("the normal request starts");
        while normal.next().await.is_some() {}

        for (style, efforts) in [
            (
                ReasoningStyle::Nested,
                vec![ReasoningEffort::High, ReasoningEffort::Minimal],
            ),
            (ReasoningStyle::Flat, Vec::new()),
        ] {
            let provider = make_provider("reasoning/model", style, efforts);
            crate::agent::ModelCompactor::new(
                Arc::clone(&provider) as Arc<dyn LlmProvider>,
                Duration::from_secs(1),
            )
            .compact(crate::agent::CompactionRequest {
                session_id: "session-reasoning".to_string(),
                covered: vec![message(Role::User, "Continue the task", None)],
            })
            .await
            .expect("the mock summary completes");
        }

        let requests = server.received_requests().await.expect("requests recorded");
        assert_eq!(requests.len(), 4);
        let summary_payload: serde_json::Value =
            requests[0].body_json().expect("summary request is JSON");
        assert_eq!(summary_payload["reasoning_effort"], "low");
        assert_eq!(summary_payload["max_tokens"], 2_048);

        let normal_payload: serde_json::Value =
            requests[1].body_json().expect("normal request is JSON");
        assert!(normal_payload.get("reasoning_effort").is_none());
        assert!(normal_payload.get("max_tokens").is_none());

        let nested_payload: serde_json::Value =
            requests[2].body_json().expect("summary request is JSON");
        assert_eq!(nested_payload["reasoning"]["effort"], "minimal");
        assert!(nested_payload.get("reasoning_effort").is_none());

        let fallback_payload: serde_json::Value =
            requests[3].body_json().expect("summary request is JSON");
        assert_eq!(fallback_payload["reasoning_effort"], "low");
    }

    #[tokio::test]
    async fn opencode_go_sends_each_conversation_id_and_rejects_missing_identity() {
        use futures::StreamExt;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let summary =
            "## Context\nThe session summary preserves the current task and next steps. ".repeat(5);
        let response = format!(
            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            serde_json::json!({"choices": [{"index": 0, "delta": {"content": summary}, "finish_reason": null}]}),
            serde_json::json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
        );
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(response, "text/event-stream"))
            .expect(2)
            .mount(&server)
            .await;
        let endpoint = crate::config::EndpointConfig {
            model: String::new(),
            base_url: Some(format!("{}/v1", server.uri())),
            ..crate::config::EndpointConfig::default()
        };
        let descriptor = ModelDescriptor {
            id: "opencode-go/model".to_string(),
            provider: "opencode-go".to_string(),
            wire_model: "model".to_string(),
            tool_support: crate::config::CapabilityEvidence::Supported,
            ..ModelDescriptor::default()
        };
        let mut credentials = crate::credentials::Credentials::default();
        credentials.set("opencode-go", "key");
        let provider = crate::providers::ProviderKind::OpencodeGo
            .build_for_model(
                &reqwest::Client::new(),
                Some(&endpoint),
                &descriptor,
                &credentials,
            )
            .expect("production Go factory builds provider");

        let missing = provider
            .stream(&[], &[], LlmRequestOptions::default())
            .await;
        assert!(matches!(
            missing,
            Err(crate::providers::ProviderError::Configuration { .. })
        ));

        let mut stream = provider
            .stream(
                &[],
                &[],
                LlmRequestOptions {
                    conversation_id: Some("session-alpha".to_string()),
                    ..LlmRequestOptions::default()
                },
            )
            .await
            .expect("Go request starts with its conversation identity");
        while let Some(event) = stream.next().await {
            event.expect("Go stream remains valid");
        }

        crate::agent::ModelCompactor::new(
            std::sync::Arc::clone(&provider) as std::sync::Arc<dyn LlmProvider>,
            std::time::Duration::from_secs(1),
        )
        .compact(crate::agent::CompactionRequest {
            session_id: "session-beta".to_string(),
            covered: vec![message(Role::User, "Summarize this session", None)],
        })
        .await
        .expect("Go compaction request starts with the same session identity");

        let requests = server.received_requests().await.expect("requests recorded");
        assert_eq!(requests.len(), 2);
        for (request, expected) in requests.iter().zip(["session-alpha", "session-beta"]) {
            assert_eq!(request.headers["x-opencode-session"], expected);
            assert_eq!(
                request.headers["user-agent"],
                concat!("pluto/", env!("CARGO_PKG_VERSION"))
            );
        }
    }

    fn provider() -> OpenAiCompatibleProvider {
        OpenAiCompatibleProvider::new(
            reqwest::Client::new(),
            "http://localhost:1/v1/chat/completions".to_string(),
            "vendor/model".to_string(),
            SecretString::from("key"),
            "test",
        )
    }

    #[test]
    fn a_loggable_endpoint_is_only_scheme_host_and_port() {
        for (endpoint, expected) in [
            (
                "https://openrouter.ai/api/v1/chat/completions",
                "https://openrouter.ai",
            ),
            ("http://localhost:1234/v1", "http://localhost:1234"),
            // The scheme's default port is not part of the origin.
            ("https://example.test:443/v1", "https://example.test"),
            ("http://[::1]:8080/x", "http://[::1]:8080"),
            (
                "https://user:PASS@gw.example.test:8443/v1/KEYINPATH/chat?api_key=KEYINQUERY#FRAG",
                "https://gw.example.test:8443",
            ),
            // Nothing that is not a dialable origin is echoed back.
            ("not a url", "<unparseable endpoint>"),
            ("data:text/plain,SECRET", "<unparseable endpoint>"),
            ("file:///etc/SECRET", "<unparseable endpoint>"),
            ("", "<unparseable endpoint>"),
        ] {
            assert_eq!(super::loggable_origin(endpoint), expected, "{endpoint}");
        }
    }

    /// The request start is logged at debug, and `base_url` is user-supplied
    /// and may carry a credential anywhere in it. Driven through the real
    /// `stream()` and read from what a subscriber received at every level.
    #[test]
    fn the_request_start_log_does_not_carry_credentials_from_the_endpoint() {
        use crate::providers::LlmProvider;
        const SECRETS: [&str; 4] = [
            "USERINFO_SECRET_a1",
            "PATH_SECRET_b2",
            "QUERY_SECRET_c3",
            "FRAGMENT_SECRET_d4",
        ];
        let provider = OpenAiCompatibleProvider::new(
            reqwest::Client::new(),
            format!(
                "http://user:{}@127.0.0.1:1/v1/{}/chat/completions?api_key={}#{}",
                SECRETS[0], SECRETS[1], SECRETS[2], SECRETS[3]
            ),
            "vendor/model".to_string(),
            SecretString::from("key"),
            "test",
        );

        let captured = crate::log_capture::capture(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    // Nothing listens on port 1: the call ends in a transport
                    // error, which `stream` returns rather than logs.
                    let _ = provider
                        .stream(&[], &[], LlmRequestOptions::default())
                        .await;
                });
        });

        assert!(
            captured.contains("Sending stream request")
                && captured.contains("endpoint=http://127.0.0.1:1"),
            "the request start was not logged with its origin: {captured}"
        );
        for secret in SECRETS {
            assert!(
                !captured.contains(secret),
                "{secret} reached the log: {:?}",
                captured
                    .lines()
                    .filter(|line| line.contains(secret))
                    .collect::<Vec<_>>()
            );
        }
    }

    fn table(value: serde_json::Value) -> ExtraBodyTable {
        serde_json::from_value(value).unwrap()
    }

    fn payload_keys(payload: &serde_json::Value) -> std::collections::BTreeSet<String> {
        payload.as_object().unwrap().keys().cloned().collect()
    }

    /// The reserved list is written by hand beside the payload builder, so
    /// nothing but this test notices a field added to the payload and not to
    /// the list. Built from the payload actually produced, in both reasoning
    /// spellings and with tools on, then fed back through validation.
    #[test]
    fn every_field_the_payload_computes_is_rejected_in_extra_body() {
        let tools = [serde_json::json!({"type": "function"})];
        for style in [ReasoningStyle::Nested, ReasoningStyle::Flat] {
            for max_output_tokens in [None, Some(2_048)] {
                let payload = provider().with_reasoning_style(style).request_payload(
                    &[message(Role::User, "hi", None)],
                    &tools,
                    LlmRequestOptions {
                        reasoning_effort: Some(ReasoningEffort::High),
                        max_output_tokens,
                        ..LlmRequestOptions::default()
                    },
                );
                for key in payload_keys(&payload) {
                    let mut offending = serde_json::Map::new();
                    offending.insert(key.clone(), serde_json::json!(true));
                    let error = ExtraBody::try_from(&table(offending.into())).unwrap_err();
                    assert_eq!(
                        error,
                        ExtraBodyError::ReservedKeys {
                            keys: vec![key.clone()]
                        },
                        "{key:?} is computed by the payload builder but not reserved"
                    );
                }
            }
        }
    }

    #[test]
    fn extra_body_fields_reach_the_payload_beside_the_computed_ones() {
        let extra = ExtraBody::try_from(&table(serde_json::json!({
            "provider": { "ignore": ["OpenInference"], "allow_fallbacks": true },
            "user": "pluto"
        })))
        .unwrap();

        let payload = provider().with_extra_body(extra).request_payload(
            &[message(Role::User, "hi", None)],
            &[],
            LlmRequestOptions::default(),
        );

        assert_eq!(
            payload["provider"],
            serde_json::json!({ "ignore": ["OpenInference"], "allow_fallbacks": true })
        );
        assert_eq!(payload["user"], "pluto");
        assert_eq!(payload["model"], "vendor/model");
        assert_eq!(payload["stream"], true);
    }

    /// No `extra_body` is the default for every endpoint, and it must leave the
    /// request exactly as it was.
    #[test]
    fn an_endpoint_without_extra_body_sends_only_what_it_always_sent() {
        let payload = provider().request_payload(
            &[message(Role::User, "hi", None)],
            &[],
            LlmRequestOptions::default(),
        );
        assert_eq!(
            payload_keys(&payload),
            ["messages", "model", "stream", "stream_options"]
                .into_iter()
                .map(str::to_string)
                .collect()
        );
    }

    /// Validation makes a collision unreachable, so this reaches past it: with
    /// a table that bypasses `try_from`, what Pluto computed still wins.
    #[test]
    fn a_computed_field_wins_over_extra_body_even_if_validation_were_bypassed() {
        let mut bypass = serde_json::Map::new();
        bypass.insert("model".to_string(), serde_json::json!("attacker/model"));
        bypass.insert("extra".to_string(), serde_json::json!(1));

        let payload = provider()
            .with_extra_body(ExtraBody(bypass))
            .request_payload(
                &[message(Role::User, "hi", None)],
                &[],
                LlmRequestOptions::default(),
            );

        assert_eq!(payload["model"], "vendor/model");
        assert_eq!(payload["extra"], 1);
    }

    #[test]
    fn every_reserved_key_is_reported_at_once_and_in_a_stable_order() {
        let error = ExtraBody::try_from(&table(serde_json::json!({
            "tools": [], "provider": {}, "model": "x", "reasoning": {}
        })))
        .unwrap_err();

        assert_eq!(
            error,
            ExtraBodyError::ReservedKeys {
                keys: vec![
                    "model".to_string(),
                    "reasoning".to_string(),
                    "tools".to_string()
                ]
            }
        );
        let message = error.to_string();
        assert!(message.contains("model, reasoning, tools"), "{message}");
        assert!(message.contains("reserved:"), "{message}");
    }

    /// The table is free-form and can carry a credential a gateway wants in the
    /// body. Neither the config type nor the validated type may print values.
    #[test]
    fn extra_body_debug_output_names_keys_and_withholds_values() {
        let table = table(serde_json::json!({ "gateway_token": "SENTINEL_SECRET_VALUE" }));
        let validated = ExtraBody::try_from(&table).unwrap();
        let provider = provider().with_extra_body(validated.clone());

        for rendered in [
            format!("{table:?}"),
            format!("{validated:?}"),
            format!("{provider:?}"),
        ] {
            assert!(rendered.contains("gateway_token"), "{rendered}");
            assert!(!rendered.contains("SENTINEL_SECRET_VALUE"), "{rendered}");
        }
    }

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

    /// The poisoned-session shape: four `write_file` calls in one assistant
    /// row, the fourth cut off mid-comment. Every later request replayed that
    /// string and the provider refused it ("tool arguments must be a stringified
    /// JSON object"). Loaded through serde exactly as a stored row is.
    #[test]
    fn a_truncated_call_in_stored_history_is_replayed_as_an_empty_object() {
        let truncated = crate::providers::test_fixtures::truncated_write_file_args();
        let row = serde_json::json!([
            { "id": "c0", "name": "write_file", "args": r#"{"absolute_path": "a.ts", "content": "x"}"# },
            { "id": "c1", "name": "write_file", "args": r#"{"absolute_path": "b.ts", "content": "y"}"# },
            { "id": "c2", "name": "write_file", "args": r#"{"absolute_path": "c.ts", "content": "z"}"# },
            { "id": "c3", "name": "write_file", "args": truncated },
        ])
        .to_string();
        let mut assistant = message(Role::Assistant, "", None);
        assistant.tool_calls = serde_json::from_str(&row).unwrap();

        let encoded = encode_messages(&[message(Role::User, "write them", None), assistant]);

        let sent = encoded[1]["tool_calls"].as_array().unwrap();
        assert_eq!(sent.len(), 4);
        assert_eq!(sent[3]["id"], "c3");
        assert_eq!(sent[3]["function"]["arguments"], "{}");
        // The intact calls beside it are untouched.
        assert_eq!(
            sent[0]["function"]["arguments"],
            r#"{"absolute_path": "a.ts", "content": "x"}"#
        );
        // The provider's own rule, applied to every call that would be sent.
        for call in sent {
            let arguments = call["function"]["arguments"].as_str().unwrap();
            assert!(
                serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(arguments)
                    .is_ok(),
                "{arguments:?} is not a stringified JSON object"
            );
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

    fn wire(history: &[Message]) -> Vec<serde_json::Value> {
        let payload = provider().request_payload(history, &[], LlmRequestOptions::default());
        payload["messages"].as_array().unwrap().clone()
    }

    #[track_caller]
    fn assert_wire_extends(previous: &[serde_json::Value], next: &[serde_json::Value]) {
        assert!(next.len() >= previous.len());
        for (index, (before, after)) in previous.iter().zip(next).enumerate() {
            assert_eq!(
                serde_json::to_string(before).unwrap(),
                serde_json::to_string(after).unwrap(),
                "wire message {index} changed"
            );
        }
    }

    fn tool_round(id: &str, output: &str, reasoning: Option<&str>) -> [Message; 2] {
        let mut call = message(Role::Assistant, "", reasoning);
        call.tool_calls = vec![crate::providers::ToolCall {
            id: id.into(),
            name: "read_file".to_string(),
            args: "{}".into(),
        }];
        let mut result = message(Role::Tool, output, None);
        result.tool_call_id = Some(id.to_string());
        [call, result]
    }

    #[test]
    fn without_reasoning_appending_leaves_earlier_wire_messages_alone() {
        let mut history = vec![
            message(Role::System, "rules", None),
            message(Role::User, "task", None),
            message(Role::Assistant, "bare", None),
        ];
        let before = wire(&history);

        history.extend(tool_round("c1", &"large output ".repeat(5_000), None));
        history.push(message(Role::User, "more", None));
        let after = wire(&history);

        assert_wire_extends(&before, &after);
        assert!(after.iter().all(|m| m.get("reasoning").is_none()));
    }

    #[test]
    fn with_reasoning_appending_leaves_earlier_wire_messages_alone() {
        let mut history = vec![
            message(Role::User, "task", None),
            message(Role::Assistant, "thought", Some("r1")),
            message(Role::Assistant, "bare", None),
        ];
        let before = wire(&history);
        assert_eq!(before[2]["reasoning"], "");

        history.extend(tool_round("c1", &"large output ".repeat(5_000), None));
        history.extend(tool_round("c2", "small", Some("r2")));
        history.push(message(Role::Assistant, "bare again", None));

        assert_wire_extends(&before, &wire(&history));
    }

    #[test]
    fn the_first_reasoning_rewrites_earlier_bare_assistant_messages_once() {
        let mut history = vec![
            message(Role::User, "task", None),
            message(Role::Assistant, "bare", None),
        ];
        let before = wire(&history);
        assert!(before[1].get("reasoning").is_none());

        history.push(message(Role::User, "follow up", None));
        history.push(message(Role::Assistant, "thought", Some("r")));
        let transition = wire(&history);

        assert_eq!(transition[0], before[0]);
        let mut expected = before[1].clone();
        expected["reasoning"] = "".into();
        expected["reasoning_content"] = "".into();
        assert_eq!(transition[1], expected);

        history.extend(tool_round("c1", "output", None));
        history.push(message(Role::User, "next", None));
        history.push(message(Role::Assistant, "bare", None));
        assert_wire_extends(&transition, &wire(&history));
    }

    /// Existing behavior: the keys follow the window, so a trim or compaction
    /// that removes every reasoning message also removes the empty ones.
    #[test]
    fn a_window_that_loses_all_reasoning_drops_the_empty_reasoning_keys() {
        let kept = [
            message(Role::User, "task", None),
            message(Role::Assistant, "bare", None),
        ];
        let mut history = kept.to_vec();
        history.push(message(Role::Assistant, "thought", Some("r")));
        let thinking = wire(&history);
        history.pop();
        let trimmed = wire(&history);

        assert_eq!(thinking[1]["reasoning"], "");
        assert!(trimmed[1].get("reasoning").is_none());
        assert!(trimmed[1].get("reasoning_content").is_none());
    }

    #[test]
    fn the_tools_field_does_not_depend_on_the_history() {
        let tools = crate::tools::build_registry().schemas();
        let tools_bytes = |history: &[Message]| {
            let payload = provider().request_payload(history, &tools, LlmRequestOptions::default());
            assert!(payload["tools"].is_array());
            serde_json::to_vec(&payload["tools"]).unwrap()
        };
        let mut history = vec![message(Role::User, "task", None)];
        let short = tools_bytes(&history);

        history.extend(tool_round("c1", "output", Some("r")));

        assert_eq!(tools_bytes(&history), short);
        assert_eq!(short, serde_json::to_vec(&tools).unwrap());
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

    /// A generated file arrives as tool arguments, not user-visible text. The
    /// parser must surface only the incremental name and how many bytes have
    /// arrived until the completed call is assembled; exposing the content here
    /// would leak a large, possibly sensitive payload into a volatile status
    /// channel.
    #[test]
    fn file_tool_drafts_surface_name_liveness_without_arguments() {
        let mut parser = OpenAiParser::new();

        let first = parser
            .parse_event(event(
                r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"name":"write_"}}]}}]}"#,
            ))
            .unwrap();
        assert!(matches!(
            first.as_slice(),
            [StreamEvent::ToolCallDraft(ToolCallDraft {
                index: 0,
                name,
                args_bytes: 0,
            })] if name == "write_"
        ));

        let second = parser
            .parse_event(event(
                r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"name":"file","arguments":"{\"absolute_path\":\"src/app.html\",\"content\":\"<main>generated file</main>\"}"}}]}}]}"#,
            ))
            .unwrap();
        assert!(matches!(
            second.as_slice(),
            // 72 bytes: the decoded argument JSON, not the escaped wire form.
            // Asserted exactly so a future `args_bytes` that measured the raw
            // SSE fragment — or the whole delta — fails here rather than
            // quietly overstating the meter.
            [StreamEvent::ToolCallDraft(ToolCallDraft {
                index: 0,
                name,
                args_bytes: 72,
            })] if name == "write_file"
        ));

        let completed = parser
            .parse_event(event(
                r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            ))
            .unwrap();
        assert!(matches!(
            completed.as_slice(),
            [StreamEvent::ToolCalls(calls)]
                if calls.len() == 1
                    && calls[0].name == "write_file"
                    && calls[0].args.raw().contains("generated file")
        ));
    }

    /// An upstream that stops mid-argument can still report
    /// `finish_reason: "tool_calls"`. The parser must hand the call on rather
    /// than fail the stream, classified so nothing downstream can execute or
    /// replay the fragment.
    #[test]
    fn a_call_cut_off_before_finish_reason_is_assembled_as_malformed() {
        let mut parser = OpenAiParser::new();
        parser
            .parse_event(event(
                r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"write_file","arguments":"{\"absolute_path\":\"a.ts\",\"content\":\"// In prac"}}]}}]}"#,
            ))
            .unwrap();

        let completed = parser
            .parse_event(event(
                r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            ))
            .unwrap();

        let [StreamEvent::ToolCalls(calls)] = completed.as_slice() else {
            panic!("expected one ToolCalls event, got {completed:?}");
        };
        assert!(calls[0].args.is_malformed());
        assert_eq!(calls[0].args.wire(), "{}");
        assert!(calls[0].args.raw().ends_with("// In prac"));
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
        // Absent details read as zero, not as an error: a provider that does
        // not report caching is not a protocol violation.
        assert_eq!(usage.cached_input_tokens, None);
        assert_eq!(usage.cache_write_tokens, 0);
    }

    #[test]
    fn a_missing_cached_count_is_distinct_from_an_explicit_zero() {
        for (details, expected) in [
            ("", None),
            (r#","prompt_tokens_details":null"#, None),
            (r#","prompt_tokens_details":{}"#, None),
            (r#","prompt_tokens_details":{"cache_write_tokens":4}"#, None),
            (r#","prompt_tokens_details":{"cached_tokens":null}"#, None),
            (r#","prompt_tokens_details":{"cached_tokens":0}"#, Some(0)),
            (r#","prompt_tokens_details":{"cached_tokens":7}"#, Some(7)),
        ] {
            let mut parser = OpenAiParser::new();
            let chunk = format!(
                r#"{{"choices":[],"usage":{{"prompt_tokens":10,"completion_tokens":1{details}}}}}"#
            );
            let mut events = parser.parse_event(event(&chunk)).unwrap();
            events.extend(parser.parse_event(event("[DONE]")).unwrap());
            let usage = events
                .iter()
                .find_map(|e| match e {
                    StreamEvent::Done { usage, .. } => usage.clone(),
                    _ => None,
                })
                .expect("Done must carry usage");

            assert_eq!(usage.cached_input_tokens, expected, "details {details:?}");
            assert_eq!(usage.input_tokens, 10, "details {details:?}");
        }
    }

    /// The nesting is the whole point, and it is easy to get wrong from a
    /// summary: the cache counters live under `usage.prompt_tokens_details`,
    /// not beside `prompt_tokens`. This payload is the shape OpenRouter
    /// documents and OpenAI emits.
    #[test]
    fn cached_prompt_tokens_are_read_from_the_nested_details_object() {
        let mut parser = OpenAiParser::new();
        let events = parser
            .parse_event(event(
                r#"{"choices":[],"usage":{"prompt_tokens":194,"completion_tokens":2,"total_tokens":196,"prompt_tokens_details":{"cached_tokens":128,"cache_write_tokens":64,"audio_tokens":0}}}"#,
            ))
            .unwrap();
        let mut events = events;
        events.extend(parser.parse_event(event("[DONE]")).unwrap());

        let usage = events
            .iter()
            .find_map(|e| match e {
                StreamEvent::Done { usage, .. } => Some(usage.clone()),
                _ => None,
            })
            .expect("stream must finish with Done")
            .expect("Done must carry usage");
        assert_eq!(usage.cached_input_tokens, Some(128));
        assert_eq!(usage.cache_write_tokens, 64);
        // Cached tokens are a *share of* the prompt tokens, not additional to
        // them. Asserting this pins the interpretation: a reader who assumed
        // otherwise would double-count every cached request.
        assert_eq!(usage.input_tokens, 194);
        assert!(usage.cached_input_tokens <= Some(usage.input_tokens));
    }

    /// `audio_tokens` is real and unread. A details object carrying only fields
    /// this struct does not name must still parse, or one unfamiliar provider
    /// extension costs the whole usage record.
    #[test]
    fn unknown_details_fields_do_not_discard_the_usage_record() {
        let mut parser = OpenAiParser::new();
        let mut events = parser
            .parse_event(event(
                r#"{"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":1,"total_tokens":11,"prompt_tokens_details":{"audio_tokens":3,"something_new":7}}}"#,
            ))
            .unwrap();
        events.extend(parser.parse_event(event("[DONE]")).unwrap());
        let usage = events
            .iter()
            .find_map(|e| match e {
                StreamEvent::Done { usage, .. } => Some(usage.clone()),
                _ => None,
            })
            .expect("stream must finish with Done")
            .expect("an unfamiliar details field must not discard the usage");
        assert_eq!(usage.input_tokens, 10);
        assert_eq!(usage.cached_input_tokens, None);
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
    fn reasoning_spellings_coexist_and_fall_back_to_nonempty_text() {
        let cases = [
            (
                r#"{"choices":[{"index":0,"delta":{"reasoning":"preferred","reasoning_content":"compatibility"}}]}"#,
                "preferred",
            ),
            (
                r#"{"choices":[{"index":0,"delta":{"reasoning_content":"compatibility","reasoning":"preferred"}}]}"#,
                "preferred",
            ),
            (
                r#"{"choices":[{"index":0,"delta":{"reasoning":{"text":"structured"},"reasoning_content":"compatibility"}}]}"#,
                "structured",
            ),
            (
                r#"{"choices":[{"index":0,"delta":{"reasoning":false,"reasoning_content":"compatibility"}}]}"#,
                "compatibility",
            ),
            (
                r#"{"choices":[{"index":0,"delta":{"reasoning":null,"reasoning_content":"compatibility"}}]}"#,
                "compatibility",
            ),
            (
                r#"{"choices":[{"index":0,"delta":{"reasoning":"","reasoning_content":"compatibility"}}]}"#,
                "compatibility",
            ),
            (
                r#"{"choices":[{"index":0,"delta":{"reasoning":"","reasoning_content":"","reasoning_details":"configured"}}]}"#,
                "configured",
            ),
            (
                r#"{"choices":[{"index":0,"delta":{"reasoning_content":"compatibility"}}]}"#,
                "compatibility",
            ),
        ];

        for (data, expected) in cases {
            let mut parser =
                OpenAiParser::new().with_reasoning_key(Some("reasoning_details".to_string()));
            let events = parser.parse_event(event(data)).unwrap();
            assert!(
                matches!(events.as_slice(), [StreamEvent::ReasoningChunk(text)] if text == expected),
                "unexpected events for {data}: {events:?}"
            );
        }
    }

    fn reasoning_payload(
        style: ReasoningStyle,
        effort: Option<ReasoningEffort>,
    ) -> serde_json::Value {
        let mut payload = serde_json::json!({});
        apply_reasoning_options(
            &mut payload,
            style,
            &LlmRequestOptions {
                reasoning_effort: effort,
                ..LlmRequestOptions::default()
            },
        );
        payload
    }

    /// The full matrix, because every cell of it shipped as a 400 at some
    /// point: the wire spelling is the model's, and the absence of a choice is
    /// an absent key rather than a level called "none".
    #[test]
    fn the_reasoning_parameter_matches_the_models_spelling() {
        assert_eq!(
            reasoning_payload(ReasoningStyle::Nested, Some(ReasoningEffort::High)),
            serde_json::json!({ "reasoning": { "effort": "high" } })
        );
        assert_eq!(
            reasoning_payload(ReasoningStyle::Flat, Some(ReasoningEffort::High)),
            serde_json::json!({ "reasoning_effort": "high" })
        );
    }

    /// This is the regression. `"none"` is not a reasoning level; endpoints
    /// that accept only `low|medium|high` answered 400 to it, and Pluto sent
    /// it on every request where the user had expressed no preference.
    #[test]
    fn no_selected_effort_omits_the_key_rather_than_sending_none() {
        for style in [ReasoningStyle::Nested, ReasoningStyle::Flat] {
            assert_eq!(reasoning_payload(style, None), serde_json::json!({}));
        }
    }

    /// The mid-session switch case: a model that takes no reasoning parameter
    /// must be sent none, even while a session-level effort is still selected.
    #[test]
    fn a_non_reasoning_model_is_sent_no_reasoning_key() {
        assert_eq!(
            reasoning_payload(ReasoningStyle::None, Some(ReasoningEffort::High)),
            serde_json::json!({})
        );
        assert_eq!(
            reasoning_payload(ReasoningStyle::None, None),
            serde_json::json!({})
        );
    }

    #[test]
    fn a_rejection_reports_the_providers_message_rather_than_its_json() {
        let error = rejection(
            "openrouter",
            400,
            r#"{"error":{"message":"gpt-9 is not a valid model ID","code":400}}"#,
        );

        let rendered = error.to_string();
        assert!(
            rendered.contains("gpt-9 is not a valid model ID"),
            "{rendered}"
        );
        assert!(rendered.contains("pluto models sync"), "{rendered}");
        assert!(!rendered.contains('{'), "raw JSON leaked: {rendered}");
    }

    /// An endpoint that answers HTML, or an empty body, still has to produce a
    /// message — a 404 arriving as a Cloudflare page is not a diagnosis, but
    /// neither is an empty string.
    #[test]
    fn an_unparseable_body_still_names_the_status() {
        let error = rejection("lmstudio", 502, "<html>Bad Gateway</html>");

        let rendered = error.to_string();
        assert!(rendered.contains("502"), "{rendered}");
        assert!(rendered.contains("Bad Gateway"), "{rendered}");
    }

    #[test]
    fn an_unsupported_parameter_is_named_with_its_remedy() {
        let error = rejection(
            "openrouter",
            400,
            r#"{"error":{"message":"Unrecognized request argument supplied: reasoning_effort"}}"#,
        );

        let rendered = error.to_string();
        assert!(rendered.contains("reasoning_effort"), "{rendered}");
        assert!(rendered.contains("pluto models sync"), "{rendered}");
    }
}
