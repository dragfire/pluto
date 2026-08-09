# VCR & WireMock Testing Strategy

## Status

Option 2 (mock server) adopted. `wiremock` is a dev-dependency of `pluto-cli`
and backs the headless end-to-end tests in `pluto-cli/src/runtime/headless.rs`,
which stand up a `MockServer` streaming OpenAI-formatted responses. The VCR
cassette pattern in section 1 was not adopted; the rest of this document is
the evaluation that led there.

## Overview

When you get beyond hacking together a quick local fuzzer, the industry relies on a few standardized patterns for testing LLM agents.

### 1. The VCR Pattern (Deterministic Playback)
**What it is:** Instead of randomly generating text, you use a library that records a real LLM HTTP interaction to a JSON "cassette" file on disk. When you run your tests, the network is blocked, and the library streams the cassette back to your engine perfectly.
**Why it's standard:** It is 100% deterministic. If a test fails, it will fail the exact same way every time. You get the realism of an LLM without the cost or flakiness. *(Rust crates: `vcr-rs` or `reqwest-mock`)*.

### 2. Mock Servers (e.g., WireMock)
**What it is:** Instead of building a fake `LlmProvider` inside your Rust code, you spin up a local HTTP server (like `wiremock`) that streams fake OpenAI-formatted JSON. You tell your standard `OpenAiCompatibleProvider` to hit `http://localhost:8080` instead of the real API.
**Why it's standard:** It tests your *entire* stack. A Rust `MockProvider` bypasses your SSE JSON parsing logic completely. A Mock Server proves that your parser, network timeouts, and JSON structs all work under load.

### 3. Property-Based Testing (`proptest`)
**What it is:** You define "properties" that your system must never violate (e.g., *"The agent must never get stuck in `ExecutingTool` indefinitely"*). You use a crate like `proptest` to automatically generate tens of thousands of random, adversarial `StreamEvent` sequences, deliberately trying to break your state machine.
**Why it's standard:** It finds edge cases human randomness misses (like what happens if the stream yields `[DONE]` without a usage payload, or yields 5 tool calls with empty arguments).

---

## Implementation Plan: WireMock Stress Test

If we're going straight to the industry standard, we need to use a Mock Server (like the `wiremock` crate). This is vastly superior to a fake trait implementation because it forces your engine to do the actual network requests, bytes streaming, and SSE JSON parsing—exactly as it would in production.

To achieve this, we need to do two things:
1. Make the `base_url` of your providers configurable so we can point them to `localhost`.
2. Write a stress-test script that spins up a `wiremock` server and blasts your engine with traffic.

### Step 1: Make `base_url` Configurable
Right now, your `new_openrouter` hardcodes the OpenRouter URL. We need to let `pluto.toml` override it for testing.

Update `pluto-engine/src/config.rs`:
```rust
#[derive(Debug, Deserialize)]
pub struct OpenRouterConfig {
    pub model: String,
    pub base_url: Option<String>, // Allow URL overrides!
}
```

Then in `pluto-engine/src/providers/mod.rs` (where you build the registry), pass the URL override down:
```rust
let base_url = config
    .openrouter
    .as_ref()
    .and_then(|c| c.base_url.clone())
    .unwrap_or_else(|| "https://openrouter.ai/api/v1/chat/completions".to_string());

// Pass it to your provider factory
let provider = openai::OpenAiCompatibleProvider::new(
    client,
    base_url,
    model,
    api_key,
    "openrouter",
);
```

### Step 2: Write the Stress Tester
We can add a new binary to your workspace specifically for stress testing.

Add `wiremock` to `pluto-engine`'s dev-dependencies (or the new binary's dependencies):
`cargo add wiremock --dev`

Here is the scaffolding for a stress test using `wiremock`. You could drop this in `pluto-engine/tests/stress_test.rs`:

```rust
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use std::time::Duration;

#[tokio::test]
async fn test_parallel_agents() {
    // 1. Boot the fake LLM server
    let mock_server = MockServer::start().await;

    // A fake SSE stream payload (an agent choosing to call a tool)
    let sse_payload = "\
        data: {\"choices\":[{\"delta\":{\"content\":\"Let me check that\"}}]}\n\n\
        data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"call_1\",\"function\":{\"name\":\"bash\",\"arguments\":\"{}\"}}]}}]}\n\n\
        data: [DONE]\n\n";

    // 2. Mount the route with simulated network delay
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_payload)
                .set_delay(Duration::from_millis(200)), // Simulate realistic LLM latency
        )
        .mount(&mock_server)
        .await;

    // 3. Point your engine at the mock server
    let base_url = format!("{}/chat/completions", mock_server.uri());
    
    todo!("Instantiate your OpenAiCompatibleProvider using this base_url");
    todo!("Spawn 1000 tokio::spawn() tasks that call provider.stream() in parallel");
    todo!("Await all tasks and ensure they successfully parsed the SSE stream!");
}
```

With this, you are testing the **real** network code, the **real** JSON parsing, and the **real** engine concurrency, all while running entirely locally.

### Step 3: `StreamChunkBuilder` for Mocking Payloads

A Builder pattern is the gold standard for tests that require heavily nested structs like OpenAI's SSE chunk format. By generating mock data from the exact same concrete types (`StreamChunk`, `ChunkChoice`, etc.) used by your parser, you guarantee that your mocks and your parsers never drift out of sync.

Here is the scaffolding for a `StreamChunkBuilder` that you can drop directly into `pluto-engine/src/providers/openai_types.rs` (or a `#[cfg(test)]` module):

```rust
pub struct StreamChunkBuilder {
    chunk: StreamChunk,
}

impl StreamChunkBuilder {
    /// Initialize with a default, empty structure
    pub fn new() -> Self {
        Self {
            chunk: StreamChunk {
                choices: vec![ChunkChoice {
                    index: 0,
                    delta: ChunkDelta {
                        content: None,
                        tool_calls: None,
                    },
                    finish_reason: None,
                }],
                usage: None,
            },
        }
    }

    /// Set the text content
    pub fn content(mut self, text: &str) -> Self {
        self.chunk.choices[0].delta.content = Some(text.to_string());
        self
    }

    /// Add a tool call (handles the Some/None wrapping for you)
    pub fn add_tool_call(mut self, id: Option<&str>, name: Option<&str>, args: Option<&str>) -> Self {
        // TODO: Ensure self.chunk.choices[0].delta.tool_calls is initialized to Some(vec![]) if it's None
        // TODO: Push a new ChunkToolCall into that vec
        self
    }

    /// Set the finish reason (e.g., 'stop' or 'tool_calls')
    pub fn finish_reason(mut self, reason: &str) -> Self {
        self.chunk.choices[0].finish_reason = Some(reason.to_string());
        self
    }

    /// Return the raw struct
    pub fn build(self) -> StreamChunk {
        self.chunk
    }

    /// Immediately format it into a valid SSE string!
    pub fn build_sse(self) -> String {
        format!("data: {}\n\n", serde_json::to_string(&self.chunk).unwrap())
    }
}
```

With that Builder implemented, your stress test payload generation becomes an absolute joy to read:

```rust
let mut sse_payload = String::new();

// 1. Text chunk
sse_payload.push_str(&StreamChunkBuilder::new().content("Let me check that").build_sse());

// 2. Tool call chunk
sse_payload.push_str(
    &StreamChunkBuilder::new()
        .add_tool_call(Some("call_1"), Some("bash"), Some("{}"))
        .build_sse(),
);

// 3. Termination
sse_payload.push_str("data: [DONE]\n\n");
```
