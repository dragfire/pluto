use std::{sync::Arc, time::Duration};

use futures::StreamExt;
use pluto_engine::credentials::SecretString;
use pluto_engine::providers::{
    LlmProvider, LlmRequestOptions,
    openai::OpenAiCompatibleProvider,
    openai_types::{ChunkChoice, StreamChunk},
};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

#[tokio::test]
async fn test_parallel_agents() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_test_writer()
        .try_init();

    let server = MockServer::start().await;
    let sse_payload = StreamPayloadBuilder::new()
        .chunk(|c| c.content("Thinking..."))
        .chunk(|c| c.content("Let me make some tool calls"))
        .chunk(|c| {
            c.add_tool_call(Some("call_1"), Some("bash"), Some("{}"))
                .finish_reason("tool_calls")
        })
        .build();

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_payload)
                .set_delay(Duration::from_millis(50)),
        )
        .mount(&server)
        .await;

    let base_url = format!("{}/chat/completions", server.uri());

    let client = reqwest::Client::new();
    let provider = Arc::new(OpenAiCompatibleProvider::new(
        client,
        base_url,
        "dummy".to_string(),
        SecretString::from("dummy"),
        "test",
    ));
    let handles: Vec<_> = (0..50)
        .map(|_| {
            let p = Arc::clone(&provider);
            tokio::spawn(async move {
                let mut stream = p
                    .stream(&[], &[], LlmRequestOptions::default())
                    .await
                    .unwrap();
                let mut events = vec![];
                while let Some(event) = stream.next().await {
                    events.push(event.unwrap());
                }
                events
            })
        })
        .collect();

    let results = futures::future::join_all(handles).await;

    for result in results {
        let events = result.expect("task panicked");
        // Every stream must have terminated with a Done event
        assert!(
            events
                .iter()
                .any(|e| matches!(e, pluto_engine::providers::StreamEvent::Done { .. })),
            "Stream did not terminate with Done"
        );
    }
}

struct StreamPayloadBuilder {
    chunks: Vec<String>,
}

impl StreamPayloadBuilder {
    fn new() -> Self {
        Self { chunks: vec![] }
    }

    fn chunk(mut self, f: impl FnOnce(StreamChunkBuilder) -> StreamChunkBuilder) -> Self {
        let chunk = f(StreamChunkBuilder::new()).build_sse();
        self.chunks.push(chunk);
        self
    }

    fn build(mut self) -> String {
        self.chunks.push("data: [DONE]\n\n".to_string());
        self.chunks.join("")
    }
}

struct StreamChunkBuilder {
    chunk: StreamChunk,
}

impl StreamChunkBuilder {
    fn new() -> Self {
        StreamChunkBuilder {
            chunk: StreamChunk {
                choices: vec![ChunkChoice::default()],
                ..StreamChunk::default()
            },
        }
    }

    fn content(mut self, text: &str) -> Self {
        self.chunk.choices[0].delta.content = Some(text.to_string());
        self
    }

    fn add_tool_call(mut self, id: Option<&str>, name: Option<&str>, args: Option<&str>) -> Self {
        let tool_calls = self.chunk.choices[0].delta.tool_calls.get_or_insert(vec![]);
        tool_calls.push(pluto_engine::providers::openai_types::ChunkToolCall {
            index: u32::try_from(tool_calls.len()).unwrap(),
            id: id.map(str::to_string),
            call_type: Some("function".to_string()),
            function: Some(pluto_engine::providers::openai_types::ChunkFunction {
                name: name.map(str::to_string),
                arguments: args.map(str::to_string),
            }),
        });

        self
    }

    fn finish_reason(mut self, reason: &str) -> Self {
        self.chunk.choices[0].finish_reason = Some(reason.to_string());
        self
    }

    fn build_sse(self) -> String {
        format!("data: {}\n\n", serde_json::to_string(&self.chunk).unwrap())
    }
}

impl Default for StreamChunkBuilder {
    fn default() -> Self {
        Self::new()
    }
}
