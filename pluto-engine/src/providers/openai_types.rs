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
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    /// Absent on providers that do not report caching, and on requests that hit
    /// no cache. `#[serde(default)]` on the struct makes both read as zeroes,
    /// which is the honest answer: no cache activity was reported.
    pub prompt_tokens_details: Option<PromptTokensDetails>,
}

/// The cache breakdown of an input-token count.
///
/// Both OpenAI and OpenRouter nest these under `usage.prompt_tokens_details`
/// with these names; the fields are `u64` for the same reason the totals are.
/// Only the two cache counters are read — `audio_tokens` is real but nothing
/// here has any use for it, and a field this struct does not name is simply
/// ignored rather than being an error.
#[derive(Serialize, Deserialize, Debug, Default, Clone, Copy)]
#[serde(default)]
pub struct PromptTokensDetails {
    /// Input tokens served from cache. Part of `prompt_tokens`, not additional
    /// to it.
    pub cached_tokens: u64,
    /// Input tokens written to cache on this request.
    pub cache_write_tokens: u64,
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
    /// Human-facing name. Empty on endpoints that publish only ids.
    pub name: String,
    pub context_length: Option<u32>,
    pub top_provider: Option<TopProvider>,
    /// Request parameters the endpoint accepts for this model.
    ///
    /// This is the field the synced catalog reads capabilities out of. An
    /// endpoint that omits it yields an empty list, which reads as "supports
    /// nothing" — correct, because a catalog that does not say a model takes
    /// `tools` is not a catalog Pluto can select an agent model from.
    pub supported_parameters: Vec<String>,
    pub architecture: Architecture,
}

#[derive(Deserialize, Debug, Default)]
#[serde(default)]
pub struct Architecture {
    pub input_modalities: Vec<String>,
    pub output_modalities: Vec<String>,
}

#[derive(Deserialize, Debug, Default)]
#[serde(default)]
pub struct TopProvider {
    pub context_length: Option<u32>,
    pub max_completion_tokens: Option<u32>,
}
