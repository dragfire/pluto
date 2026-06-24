use reqwest::Client;

use crate::providers::openai::OpenAiCompatibleProvider;

pub fn new_openrouter(
    client: Client,
    model: String,
    api_key: String,
    base_url: Option<String>,
) -> OpenAiCompatibleProvider {
    let url = base_url.unwrap_or("https://openrouter.ai/api/v1/chat/completions".to_string());
    OpenAiCompatibleProvider::new(client, url, model, api_key, "openrouter")
}
