use serde::{Deserialize, Serialize};

// ---------- Stream Types ---------
/// One `data:` chunk of an OpenAI-compatible stream. Every field defaults:
/// only `choices`/`usage` carry meaning here, and a provider that omits a
/// metadata field it considers optional must not abort the turn with a parse
/// error. The final usage chunk, notably, carries an empty `choices` array.
#[derive(Serialize, Deserialize, Debug, Default)]
#[serde(default)]
pub struct StreamChunk {
    pub id: String,
    pub object: String,
    pub created: u64,
    pub model: String,
    pub choices: Vec<ChunkChoice>,
    pub usage: Option<ChunkUsage>,
}

#[derive(Serialize, Deserialize, Debug, Default)]
pub struct ChunkChoice {
    pub index: u32,
    pub delta: ChunkDelta,
    pub finish_reason: Option<String>,
    pub native_finish_reason: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Default)]
pub struct ChunkDelta {
    pub role: Option<String>,
    pub content: Option<String>,
    #[serde(alias = "reasoning_content")]
    pub reasoning: Option<serde_json::Value>,
    pub tool_calls: Option<Vec<ChunkToolCall>>,
    #[serde(flatten)]
    pub extra: std::collections::BTreeMap<String, serde_json::Value>,
}

#[derive(Serialize, Deserialize, Debug, Default)]
pub struct ChunkToolCall {
    pub index: u32,

    pub id: Option<String>,
    pub call_type: Option<String>,
    pub function: Option<ChunkFunction>,
}

#[derive(Serialize, Deserialize, Debug, Default)]
pub struct ChunkFunction {
    pub name: Option<String>,

    pub arguments: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Default)]
#[serde(default)]
pub struct ChunkUsage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
}

// ---------- Model catalog ----------

/// `GET {base}/models`, read permissively: the OpenAI shape carries no context
/// length at all, while OpenRouter adds one per model and another per routed
/// endpoint. Every field defaults, so the same struct reads both and simply
/// answers `None` where the field does not exist.
#[derive(Deserialize, Debug, Default)]
#[serde(default)]
pub struct ModelCatalog {
    pub data: Vec<CatalogEntry>,
}

#[derive(Deserialize, Debug, Default)]
#[serde(default)]
pub struct CatalogEntry {
    pub id: String,
    pub context_length: Option<u32>,
    pub top_provider: Option<TopProvider>,
}

#[derive(Deserialize, Debug, Default)]
#[serde(default)]
pub struct TopProvider {
    pub context_length: Option<u32>,
}
