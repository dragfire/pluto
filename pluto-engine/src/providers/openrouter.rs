use reqwest::Client;

use crate::providers::openai::OpenAiCompatibleProvider;

pub fn new_openrouter(client: Client, model: String, api_key: String) -> OpenAiCompatibleProvider {
    OpenAiCompatibleProvider::new(
        client,
        "https://openrouter.ai/api/v1/chat/completions".to_string(),
        model,
        api_key,
        "openrouter",
    )
}
