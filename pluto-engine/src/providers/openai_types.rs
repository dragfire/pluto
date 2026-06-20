use serde::{Deserialize, Serialize};

// --------- Streaming ------------
#[derive(Debug)]
pub enum StreamEvent {
    // A chunk of text content
    TextChunk(String),

    // A chunk of Reasoning (CoT) text
    ReasoningChunk(String),

    ToolCalls(Vec<ToolCall>),

    // Terminal event: stream is complete
    Done {
        stop_reason: StopReason,
        usage: Option<TokenUsage>,
    },

    // An error occurred mid-stream
    Error(String),
}

#[derive(Debug, Clone)]
pub enum StopReason {
    EndTurn,
    MaxTokens,
    ToolCalls,
    Error,
}

#[derive(Debug, Clone)]
pub struct TokenUsage {
    pub input_tokens: u32,
    pub output_tokens: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub args: String,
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
