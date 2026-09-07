//! OpenCode Zen's OpenAI-compatible model catalog adapter.
//!
//! OpenCode's `/models` response currently omits capability evidence. That
//! omission remains `unknown`; models.dev or an explicit config override may
//! fill it later, but discovery itself never turns a listed model into an
//! agent-capable model by assumption.

use async_trait::async_trait;
use std::fmt;

use super::{
    CredentialCheck, DiscoveryResult, ModelSource, ModelSourceError, discover_openai_compatible,
};
use crate::credentials::SecretString;

pub struct OpenCodeSource {
    client: reqwest::Client,
    provider: String,
    base_url: String,
    api_key: Option<SecretString>,
}

impl fmt::Debug for OpenCodeSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OpenCodeSource")
            .field("provider", &self.provider)
            .finish_non_exhaustive()
    }
}

impl OpenCodeSource {
    pub fn new(
        client: reqwest::Client,
        provider: impl Into<String>,
        base_url: impl Into<String>,
        api_key: Option<SecretString>,
    ) -> Self {
        Self {
            client,
            provider: provider.into(),
            base_url: base_url.into(),
            api_key,
        }
    }
}

#[async_trait]
impl ModelSource for OpenCodeSource {
    fn provider(&self) -> &str {
        &self.provider
    }

    async fn discover(&self) -> Result<DiscoveryResult, ModelSourceError> {
        discover_openai_compatible(
            &self.client,
            &self.provider,
            &self.base_url,
            self.api_key.as_ref(),
        )
        .await
    }

    async fn verify_credential(&self) -> Result<CredentialCheck, ModelSourceError> {
        Ok(CredentialCheck::Unsupported)
    }
}
