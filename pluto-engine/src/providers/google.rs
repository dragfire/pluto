use anyhow::{Context, Result};
use async_trait::async_trait;

use crate::providers::{LlmProvider, TokenStream};
use crate::registry::Named;
use crate::store::Message;

pub struct GoogleProvider {
    pub client: reqwest::Client,
    pub model: String,
    pub api_key: String,
}

impl Named for GoogleProvider {
    fn name(&self) -> &'static str {
        "google"
    }
}

#[async_trait]
impl LlmProvider for GoogleProvider {
    async fn stream(
        &self,
        _history: &[Message],
        _tools: &[serde_json::Value],
    ) -> Result<TokenStream> {
        unimplemented!();
    }
}
