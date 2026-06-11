use anyhow::Result;
use async_trait::async_trait;

use crate::store::Message;
use crate::registry::Registry;

pub enum LlmResponse {
    Text(String),
    ToolCall { name: String, args: String },
}

#[async_trait]
pub trait LlmProvider: Send + Sync {
    async fn send_messages(&self, history: &[Message]) -> Result<LlmResponse>;
}

pub type LlmProviderRegistry = Registry<dyn LlmProvider>;

pub struct GoogleProvider {
    pub client: reqwest::Client,
    pub model: String,
}

#[async_trait]
impl LlmProvider for GoogleProvider {
    async fn send_messages(&self, _history: &[Message]) -> Result<LlmResponse> {
        unimplemented!();
    }
}
