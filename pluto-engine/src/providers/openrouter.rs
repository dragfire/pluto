use reqwest::Client;

use crate::credentials::SecretString;
use crate::providers::openai::OpenAiCompatibleProvider;
use crate::providers::{ProviderKind, openai_compatible};

/// Build the OpenRouter provider for `model`.
///
/// `base_url` is normalized through [`openai_compatible`]'s call to
/// `chat_completions_url`, the same way `opencode` and `lmstudio` normalize
/// theirs. It used to be taken verbatim, which made the natural config —
/// `base_url = "https://openrouter.ai/api/v1"`, the form every
/// OpenAI-compatible client documents — post the chat request to
/// OpenRouter's index page. That returns 200 and an HTML document, so the SSE
/// parser saw no events and the turn produced nothing at all: no error, no
/// output. Only the `None` case worked, because its default already spelled out
/// the full endpoint.
pub fn new_openrouter(
    client: Client,
    model: String,
    api_key: SecretString,
    base_url: Option<String>,
) -> OpenAiCompatibleProvider {
    let base_url =
        base_url.unwrap_or_else(|| ProviderKind::Openrouter.default_base_url().to_string());
    openai_compatible(client, &base_url, model, api_key, "openrouter")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Either form of `base_url` has to reach the completions endpoint: a
    /// config that names the API root is the documented shape, and a config
    /// that names the endpoint outright is what the default does.
    #[test]
    fn every_configured_base_url_reaches_the_completions_endpoint() {
        let endpoint = "https://openrouter.ai/api/v1/chat/completions";
        let url_for = |base: Option<&str>| {
            new_openrouter(
                Client::new(),
                "some/model".to_string(),
                SecretString::from("key"),
                base.map(str::to_string),
            )
            .endpoint()
            .to_string()
        };

        assert_eq!(url_for(None), endpoint);
        assert_eq!(url_for(Some("https://openrouter.ai/api/v1")), endpoint);
        assert_eq!(url_for(Some("https://openrouter.ai/api/v1/")), endpoint);
        assert_eq!(url_for(Some(endpoint)), endpoint);
        // A proxy or gateway keeps its own host, and still gets the path.
        assert_eq!(
            url_for(Some("http://localhost:8080/openrouter/v1")),
            "http://localhost:8080/openrouter/v1/chat/completions"
        );
    }
}
