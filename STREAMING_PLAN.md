# Streaming Architecture Plan

## Goal

Refactor `LlmProvider` to return a token stream instead of blocking on the full response, enabling real-time output in the `pluto-cli` REPL and future SSE endpoint.

---

## 1. New Types — `providers/mod.rs`

```rust
use std::pin::Pin;
use futures::Stream;

/// A single event in the LLM streaming response.
pub enum StreamEvent {
    /// A chunk of text content.
    TextChunk(String),
    /// A tool call delta (partial JSON arguments from the model).
    ToolCallDelta {
        id: String,
        name: String,
        args_chunk: String,
    },
    /// Terminal event: stream is complete.
    Done {
        stop_reason: StopReason,
        usage: Option<TokenUsage>,
    },
    /// Terminal event: an error occurred mid-stream.
    Error(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum StopReason {
    EndTurn,
    MaxTokens,
    ToolCalls,
    Error,
}

#[derive(Debug, Clone)]
pub struct TokenUsage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
}

#[async_trait]
pub trait LlmProvider: Named + Send + Sync {
    /// Non-streaming convenience (keep for tests / simple cases).
    async fn send_messages(
        &self,
        history: &[Message],
        tools: &[serde_json::Value],
    ) -> Result<LlmResponse>;

    /// Returns a streaming response.
    fn stream(
        &self,
        history: &[Message],
        tools: &[serde_json::Value],
    ) -> Pin<Box<dyn Stream<Item = Result<StreamEvent>> + Send + '_>>;
}
```

### Design decisions

| Decision | Rationale |
|---|---|
| `Result<StreamEvent>` item type | Mid-stream errors (connection drop, bad JSON) surface gracefully without silent termination. |
| `ToolCallDelta` (not assembled `ToolCall`) | OpenRouter/OpenAI send tool call arguments as incremental JSON string chunks. The `Agent` assembles them. |
| `Done` with `StopReason` | Agent needs to know *why* the stream ended to decide the next state transition. |
| `'_` lifetime on returned `Stream` | Ties stream lifetime to `&self` — HTTP response body borrows the provider's `reqwest::Client`. |
| Keep `send_messages()` | Useful as a fallback and for existing tests. Deprecate later. |

---

## 2. Agent Changes — `agent.rs`

```rust
use futures::StreamExt;

impl<H: HistoryStore> Agent<H> {
    pub async fn step_thinking_stream(
        &self,
        session_id: &str,
    ) -> Result<AgentState> {
        let history = self.history_store.load_history(session_id).await?;
        let tools = self.tools.schemas();
        let provider = self.llm_providers
            .get(&self.active_provider_id)
            .context("active provider not found")?;

        let mut stream = provider.stream(&history, &tools);
        let mut full_text = String::new();
        let mut tool_call_deltas: Vec<ToolCallDelta> = Vec::new();

        while let Some(event) = stream.next().await {
            match event? {
                StreamEvent::TextChunk(chunk) => {
                    full_text.push_str(&chunk);
                    // TODO: emit to broadcast event bus for real-time CLI display
                }
                StreamEvent::ToolCallDelta { id, name, args_chunk } => {
                    // TODO: accumulate deltas into tool_call_deltas
                }
                StreamEvent::Done { stop_reason, .. } => match stop_reason {
                    StopReason::ToolCalls => {
                        // assemble deltas → Vec<ToolCall>
                        // transition to ExecutingTool
                    }
                    StopReason::EndTurn => {
                        // save full_text to history
                        // transition to AwaitingUser
                    }
                    StopReason::MaxTokens => {
                        // warn + transition to AwaitingUser
                    }
                    StopReason::Error => { /* handle */ }
                },
                StreamEvent::Error(err) => {
                    tracing::error!(%err, "stream error");
                    break;
                }
            }
        }

        // TODO: return appropriate AgentState
        Ok(AgentState::AwaitingUser)
    }
}
```

### Tool call delta assembly strategy

Because providers emit partial JSON `args_chunk` strings for each tool call, the agent needs to:

1. Maintain a `HashMap<String, (String, String)>` — maps `tool_call_id` → `(name, concatenated_args)`.
2. On each `ToolCallDelta`, append `args_chunk` to the entry's args string.
3. On `Done(ToolCalls)`, iterate the map, parse each concatenated args string as JSON, and build `Vec<ToolCall>`.
4. Transition to `ExecutingTool { calls }`.

---

## 3. Provider Implementations

### 3a. `OpenRouterProvider::stream()` — `providers/openrouter.rs`

OpenRouter supports streaming via `stream: true` in the OpenAI-compatible `/chat/completions` endpoint. Each SSE line looks like:

```
data: {"choices":[{"delta":{"content":"Hello"}}]}
data: [DONE]
```

**Implementation approach:**

1. Send the same JSON body as `send_messages()`, but add `"stream": true`.
2. Call `client.post(...).send().await?` and get the response body as a byte stream (`response.bytes_stream()`).
3. Parse SSE lines: split on `\n`, strip `data: ` prefix, ignore `[DONE]`.
4. For each JSON chunk, deserialize into a partial response struct (reuse existing `OpenRouterResponse` shapes but with `delta` instead of `message`).
5. Map each delta to a `StreamEvent` and yield it.
6. Aggregate usage stats from the final chunk into `StreamEvent::Done`.

**Partial response structs:**

```rust
#[derive(Deserialize)]
struct StreamChunk {
    choices: Vec<StreamDelta>,
}

#[derive(Deserialize)]
struct StreamDelta {
    delta: DeltaContent,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct DeltaContent {
    content: Option<String>,
    tool_calls: Option<Vec<DeltaToolCall>>,
}

#[derive(Deserialize)]
struct DeltaToolCall {
    index: usize,
    id: Option<String>,
    function: Option<DeltaFunction>,
}

#[derive(Deserialize)]
struct DeltaFunction {
    name: Option<String>,
    arguments: Option<String>,
}
```

### 3b. `GoogleProvider::stream()` — `providers/google.rs`

Gemini streaming uses a different endpoint pattern (`?alt=sse`) or the `streamGenerateContent` RPC.

**Implementation approach:**

1. POST to `https://generativelanguage.googleapis.com/v1beta/models/{model}:streamGenerateContent?key={api_key}`.
2. Parse SSE responses — each line is a complete JSON object (not incremental deltas like OpenAI).
3. Each chunk contains `candidates[0].content.parts[0].text` and optionally `functionCall` data.
4. Map to `StreamEvent::TextChunk` or `StreamEvent::ToolCallDelta`.
5. Emit `StreamEvent::Done` when the stream ends.

---

## 4. CLI Integration — `pluto-cli/src/main.rs`

Once the agent emits streaming events, the REPL needs to display them in real-time.

**Approach:**

1. Instead of calling `agent.run_loop()` (which blocks until the full response is ready), the CLI calls `agent.step_thinking_stream()` in a loop.
2. Each `StreamEvent::TextChunk` is printed immediately via `print!()` + `stdout().flush()`.
3. The existing `termimad` rendering can still format the final assembled response.

**Skeleton:**

```rust
// In the REPL loop, replace:
//   let state = agent.step_agent(session_id).await?;
// With:
//   let mut stream = agent.stream_thinking(session_id).await?;
//   while let Some(event) = stream.next().await {
//       match event? {
//           StreamEvent::TextChunk(s) => { print!("{}", s); stdout().flush()?; }
//           StreamEvent::Done { .. } => { /* finish rendering */ }
//           _ => {}
//       }
//   }
```

---

## 5. Migration Sequence

```
Step 1  ─ Add StreamEvent, StopReason, TokenUsage to providers/mod.rs
Step 2  ─ Add stream() to LlmProvider trait (no default impl)
Step 3  ─ Implement stream() on OpenRouterProvider
Step 4  ─ Implement stream() on GoogleProvider
Step 5  ─ Add step_thinking_stream() + internal delta assembly in agent.rs
Step 6  ─ Wire REPL to stream events in pluto-cli/src/main.rs
Step 7  ─ Integration test: mock provider that yields TextChunk + Done
Step 8  ─ Deprecate send_messages() (later, after streaming is stable)
```

---

## 6. Open Questions

| Question | Candidate Answer |
|---|---|
| Should `stream()` be fallible at construction time? | Yes — the method itself can `Result<Pin<Box<...>>>` if the HTTP request setup fails before yielding the first event. |
| Buffer size for CLI output? | Write Each `TextChunk` immediately — no buffering needed; `stdout().flush()` is sufficient. |
| Backpressure? | `futures::Stream` handles this naturally — the agent polls at its own pace. |
| Reconnection on dropped stream? | Out of scope for v1. Log the error and surface it to the user. |

---

## 7. Architecture Visualization

```text
┌────────────────────────────────────────────────────────┐
│                      OpenRouter API                    │
│   (Emits raw Server-Sent Events with JSON deltas)      │
└───────────────────────────┬────────────────────────────┘
                            │
                      [ HTTP Stream ]
                            ▼
┌────────────────────────────────────────────────────────┐
│                 LlmProvider (openrouter.rs)            │
│ 1. Parses raw SSE bytes via `reqwest-eventsource`      │
│ 2. Navigates deeply nested JSON to find string pieces  │
│ 3. Wraps the piece in a `StreamEvent` enum variant     │
└───────────────────────────┬────────────────────────────┘
                            │
           [ Pin<Box<dyn Stream<Item=StreamEvent>>> ]
                            ▼
┌────────────────────────────────────────────────────────┐
│                    Agent (agent.rs)                    │
│    while let Some(event) = stream.next().await {       │
└───────┬───────────────────┬─────────────────────┬──────┘
        │                   │                     │
[TextChunk /         [ToolCallDelta]            [Done]
 ReasoningChunk]            │                     │
        │                   ▼                     ▼
        │         ┌───────────────────┐  ┌─────────────────┐
        │         │   Buffer Map      │  │ 1. Save Full    │
        ▼         │(Stitch JSON args) │  │    Text to DB   │
┌───────────────┐ │                   │  │ 2. Parse Tools  │
│    STDOUT     │ └───────────────────┘  │    to Vec       │
│ (Typewriter   │                        │ 3. Transition   │
│  Effect)      │                        │    State        │
└───────────────┘                        └─────────────────┘
```
