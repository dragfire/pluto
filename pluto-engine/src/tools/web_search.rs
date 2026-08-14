//! Provider-neutral web search with native provider adapters.
//!
//! The tool deliberately returns source metadata and snippets rather than a
//! provider-generated answer. That keeps the model's synthesis step explicit
//! and gives it URLs it can cite or inspect in a later turn.

use std::{
    collections::HashMap,
    fmt,
    sync::{Arc, OnceLock},
    time::Duration,
};

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::WebSearchConfig;
use crate::credentials::{Credentials, SecretString};
use crate::registry::Named;
use crate::tools::{ExecutionContext, Tool, ToolOutput};

const MAX_RESULTS: usize = 20;
const MAX_QUERY_CHARS: usize = 4_096;
const MAX_TITLE_CHARS: usize = 512;
const MAX_URL_CHARS: usize = 2_048;
const MAX_SNIPPET_CHARS: usize = 2_000;

/// A provider-neutral search request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebSearchRequest {
    pub query: String,
    pub max_results: usize,
    pub topic: Option<String>,
    pub time_range: Option<String>,
    pub include_domains: Vec<String>,
    pub exclude_domains: Vec<String>,
}

/// A normalized source returned by a search backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WebSearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

/// A provider-neutral search response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebSearchResponse {
    pub results: Vec<WebSearchResult>,
}

/// Errors at the external search boundary.
#[derive(Debug, Error)]
pub enum WebSearchError {
    #[error("web search provider {provider:?} is not supported")]
    UnsupportedProvider { provider: String },
    #[error("web search credential environment variable is empty")]
    EmptyCredentialEnvironment,
    #[error("web search credential {environment} is not configured")]
    MissingCredential { environment: String },
    #[error("web search configuration is invalid: {message}")]
    Configuration { message: String },
    #[error("web search request timed out after {seconds} seconds")]
    Timeout { seconds: u64 },
    #[error("web search provider returned HTTP {status}")]
    Http { status: u16 },
    #[error("web search transport failed: {source}")]
    Transport {
        #[source]
        source: reqwest::Error,
    },
    #[error("web search provider returned an invalid response: {source}")]
    Protocol {
        #[source]
        source: reqwest::Error,
    },
    #[error("web search provider {provider:?} failed: {source}")]
    Provider {
        provider: String,
        #[source]
        source: Box<WebSearchError>,
    },
    #[error("all configured web search providers failed: {failures}")]
    AllProvidersFailed { failures: String },
}

impl WebSearchError {
    fn is_retryable(&self) -> bool {
        match self {
            Self::Timeout { .. } | Self::Transport { .. } => true,
            Self::Http { status } => matches!(*status, 408 | 425 | 429) || *status >= 500,
            Self::UnsupportedProvider { .. }
            | Self::EmptyCredentialEnvironment
            | Self::MissingCredential { .. }
            | Self::Configuration { .. }
            | Self::Protocol { .. }
            | Self::Provider { .. }
            | Self::AllProvidersFailed { .. } => false,
        }
    }
}

/// Backend seam for additional search providers.
#[async_trait]
pub trait WebSearchBackend: fmt::Debug + Send + Sync {
    async fn search(&self, request: &WebSearchRequest)
    -> Result<WebSearchResponse, WebSearchError>;
}

/// Tavily's native HTTP backend.
#[derive(Debug)]
pub struct TavilyBackend {
    client: reqwest::Client,
    endpoint: String,
    api_key: SecretString,
    timeout: Duration,
    timeout_seconds: u64,
}

impl TavilyBackend {
    pub fn new(
        client: reqwest::Client,
        api_key: impl Into<SecretString>,
        base_url: impl AsRef<str>,
        timeout: Duration,
    ) -> Result<Self, WebSearchError> {
        let base_url = base_url.as_ref().trim_end_matches('/');
        if base_url.is_empty() {
            return Err(WebSearchError::Configuration {
                message: "base_url must not be empty".to_string(),
            });
        }
        if timeout.is_zero() {
            return Err(WebSearchError::Configuration {
                message: "timeout must be positive".to_string(),
            });
        }
        let api_key = api_key.into();
        if api_key.is_empty() {
            return Err(WebSearchError::Configuration {
                message: "API key must not be empty".to_string(),
            });
        }

        Ok(Self {
            client,
            endpoint: format!("{base_url}/search"),
            api_key,
            timeout,
            timeout_seconds: timeout.as_secs().max(1),
        })
    }
}

#[async_trait]
impl WebSearchBackend for TavilyBackend {
    async fn search(
        &self,
        request: &WebSearchRequest,
    ) -> Result<WebSearchResponse, WebSearchError> {
        let payload = TavilySearchRequest {
            query: &request.query,
            max_results: request.max_results,
            topic: request.topic.as_deref(),
            time_range: request.time_range.as_deref(),
            include_domains: &request.include_domains,
            exclude_domains: &request.exclude_domains,
            include_answer: false,
            include_raw_content: false,
            include_images: false,
            include_favicon: false,
        };

        let request = self
            .client
            .post(&self.endpoint)
            .bearer_auth(self.api_key.expose())
            .json(&payload)
            .send();
        let response = tokio::time::timeout(self.timeout, async {
            let response = request
                .await
                .map_err(|source| WebSearchError::Transport { source })?;
            let status = response.status();
            if !status.is_success() {
                return Err(WebSearchError::Http {
                    status: status.as_u16(),
                });
            }
            response
                .json::<TavilySearchResponse>()
                .await
                .map_err(|source| WebSearchError::Protocol { source })
        })
        .await
        .map_err(|_| WebSearchError::Timeout {
            seconds: self.timeout_seconds,
        })??;

        Ok(WebSearchResponse {
            results: response
                .results
                .into_iter()
                .map(|result| WebSearchResult {
                    title: result.title,
                    url: result.url,
                    snippet: result.content,
                })
                .collect(),
        })
    }
}

#[derive(Debug, Serialize)]
struct TavilySearchRequest<'a> {
    query: &'a str,
    max_results: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    topic: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    time_range: Option<&'a str>,
    include_domains: &'a [String],
    exclude_domains: &'a [String],
    include_answer: bool,
    include_raw_content: bool,
    include_images: bool,
    include_favicon: bool,
}

#[derive(Debug, Deserialize)]
struct TavilySearchResponse {
    results: Vec<TavilySearchResult>,
}

#[derive(Debug, Deserialize)]
struct TavilySearchResult {
    title: String,
    url: String,
    content: String,
}

/// Brave Search's native HTTP backend.
#[derive(Debug)]
pub struct BraveBackend {
    client: reqwest::Client,
    web_endpoint: String,
    news_endpoint: String,
    api_key: SecretString,
    timeout: Duration,
    timeout_seconds: u64,
}

impl BraveBackend {
    pub fn new(
        client: reqwest::Client,
        api_key: impl Into<SecretString>,
        base_url: impl AsRef<str>,
        timeout: Duration,
    ) -> Result<Self, WebSearchError> {
        let base_url = base_url.as_ref().trim_end_matches('/');
        if base_url.is_empty() {
            return Err(WebSearchError::Configuration {
                message: "base_url must not be empty".to_string(),
            });
        }
        if timeout.is_zero() {
            return Err(WebSearchError::Configuration {
                message: "timeout must be positive".to_string(),
            });
        }
        let api_key = api_key.into();
        if api_key.is_empty() {
            return Err(WebSearchError::Configuration {
                message: "API key must not be empty".to_string(),
            });
        }

        Ok(Self {
            client,
            web_endpoint: format!("{base_url}/web/search"),
            news_endpoint: format!("{base_url}/news/search"),
            api_key,
            timeout,
            timeout_seconds: timeout.as_secs().max(1),
        })
    }
}

#[async_trait]
impl WebSearchBackend for BraveBackend {
    async fn search(
        &self,
        request: &WebSearchRequest,
    ) -> Result<WebSearchResponse, WebSearchError> {
        let query = brave_query(request);
        if query.chars().count() > 400 || query.split_whitespace().count() > 50 {
            return Err(WebSearchError::Configuration {
                message: "Brave queries must be at most 400 characters and 50 words".to_string(),
            });
        }

        let freshness = request.time_range.as_deref().map(brave_freshness);
        let endpoint = if request.topic.as_deref() == Some("news") {
            &self.news_endpoint
        } else {
            &self.web_endpoint
        };
        let is_news = request.topic.as_deref() == Some("news");
        let mut http_request = self
            .client
            .get(endpoint)
            .header("X-Subscription-Token", self.api_key.expose())
            .query(&[("q", query.as_str())])
            .query(&[("count", request.max_results)]);
        if let Some(freshness) = freshness {
            http_request = http_request.query(&[("freshness", freshness)]);
        }
        let http_request = http_request.send();
        let response = tokio::time::timeout(self.timeout, async {
            let response = http_request
                .await
                .map_err(|source| WebSearchError::Transport { source })?;
            let status = response.status();
            if !status.is_success() {
                return Err(WebSearchError::Http {
                    status: status.as_u16(),
                });
            }
            if is_news {
                response
                    .json::<BraveNewsResponse>()
                    .await
                    .map(|response| response.results)
                    .map_err(|source| WebSearchError::Protocol { source })
            } else {
                response
                    .json::<BraveWebResponse>()
                    .await
                    .map(|response| response.web.map(|web| web.results).unwrap_or_default())
                    .map_err(|source| WebSearchError::Protocol { source })
            }
        })
        .await
        .map_err(|_| WebSearchError::Timeout {
            seconds: self.timeout_seconds,
        })??;

        Ok(WebSearchResponse {
            results: response
                .into_iter()
                .map(|result| WebSearchResult {
                    title: result.title,
                    url: result.url,
                    snippet: result.description,
                })
                .collect(),
        })
    }
}

fn brave_query(request: &WebSearchRequest) -> String {
    let mut query = request.query.clone();
    for domain in &request.include_domains {
        let domain = domain.trim();
        if !domain.is_empty() {
            query.push_str(" site:");
            query.push_str(domain);
        }
    }
    for domain in &request.exclude_domains {
        let domain = domain.trim();
        if !domain.is_empty() {
            query.push_str(" -site:");
            query.push_str(domain);
        }
    }
    query
}

fn brave_freshness(value: &str) -> &str {
    match value {
        "day" | "d" => "pd",
        "week" | "w" => "pw",
        "month" | "m" => "pm",
        "year" | "y" => "py",
        _ => value,
    }
}

#[derive(Debug, Deserialize)]
struct BraveWebResponse {
    web: Option<BraveWebResults>,
}

#[derive(Debug, Deserialize)]
struct BraveNewsResponse {
    results: Vec<BraveSearchResult>,
}

#[derive(Debug, Deserialize)]
struct BraveWebResults {
    results: Vec<BraveSearchResult>,
}

#[derive(Debug, Deserialize)]
struct BraveSearchResult {
    title: String,
    url: String,
    #[serde(default)]
    description: String,
}

/// DuckDuckGo's keyless Instant Answer HTTP backend.
///
/// DuckDuckGo's public endpoint does not expose ordinary ranked web results;
/// it returns abstracts, definitions, and related topics. The normalized
/// response makes that limitation visible through the result set rather than
/// scraping the consumer search page.
#[derive(Debug)]
pub struct DuckDuckGoBackend {
    client: reqwest::Client,
    endpoint: String,
    timeout: Duration,
    timeout_seconds: u64,
}

impl DuckDuckGoBackend {
    pub fn new(
        client: reqwest::Client,
        base_url: impl AsRef<str>,
        timeout: Duration,
    ) -> Result<Self, WebSearchError> {
        let base_url = base_url.as_ref().trim_end_matches('/');
        if base_url.is_empty() {
            return Err(WebSearchError::Configuration {
                message: "base_url must not be empty".to_string(),
            });
        }
        if timeout.is_zero() {
            return Err(WebSearchError::Configuration {
                message: "timeout must be positive".to_string(),
            });
        }

        Ok(Self {
            client,
            endpoint: base_url.to_string(),
            timeout,
            timeout_seconds: timeout.as_secs().max(1),
        })
    }
}

#[async_trait]
impl WebSearchBackend for DuckDuckGoBackend {
    async fn search(
        &self,
        request: &WebSearchRequest,
    ) -> Result<WebSearchResponse, WebSearchError> {
        if request
            .topic
            .as_deref()
            .is_some_and(|topic| topic != "general")
            || request.time_range.is_some()
            || !request.include_domains.is_empty()
            || !request.exclude_domains.is_empty()
        {
            return Err(WebSearchError::Configuration {
                message:
                    "DuckDuckGo Instant Answers do not support topic, time_range, or domain filters"
                        .to_string(),
            });
        }

        let max_results = request.max_results;
        let http_request = self
            .client
            .get(&self.endpoint)
            .query(&[
                ("q", request.query.as_str()),
                ("format", "json"),
                ("no_html", "1"),
                ("no_redirect", "1"),
                ("skip_disambig", "1"),
            ])
            .send();
        let response = tokio::time::timeout(self.timeout, async {
            let response = http_request
                .await
                .map_err(|source| WebSearchError::Transport { source })?;
            let status = response.status();
            if !status.is_success() {
                return Err(WebSearchError::Http {
                    status: status.as_u16(),
                });
            }
            response
                .json::<DuckDuckGoResponse>()
                .await
                .map_err(|source| WebSearchError::Protocol { source })
        })
        .await
        .map_err(|_| WebSearchError::Timeout {
            seconds: self.timeout_seconds,
        })??;

        Ok(WebSearchResponse {
            results: response.results(max_results, &request.query),
        })
    }
}

#[derive(Debug, Deserialize)]
struct DuckDuckGoResponse {
    #[serde(rename = "AbstractText", default)]
    abstract_text: String,
    #[serde(rename = "AbstractURL", default)]
    abstract_url: String,
    #[serde(rename = "Answer", default)]
    answer: String,
    #[serde(rename = "Definition", default)]
    definition: String,
    #[serde(rename = "DefinitionURL", default)]
    definition_url: String,
    #[serde(rename = "Heading", default)]
    heading: String,
    #[serde(rename = "RelatedTopics", default)]
    related_topics: Vec<DuckDuckGoTopic>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum DuckDuckGoTopic {
    Result(DuckDuckGoTopicResult),
    Group(DuckDuckGoTopicGroup),
}

#[derive(Debug, Deserialize)]
struct DuckDuckGoTopicResult {
    #[serde(rename = "FirstURL")]
    url: String,
    #[serde(rename = "Text")]
    text: String,
}

#[derive(Debug, Deserialize)]
struct DuckDuckGoTopicGroup {
    #[serde(rename = "Topics")]
    topics: Vec<DuckDuckGoTopic>,
}

impl DuckDuckGoResponse {
    fn results(self, max_results: usize, query: &str) -> Vec<WebSearchResult> {
        let mut results = Vec::new();
        if !self.abstract_url.is_empty() && !self.abstract_text.is_empty() {
            results.push(WebSearchResult {
                title: self.heading,
                url: self.abstract_url,
                snippet: self.abstract_text,
            });
        } else if !self.answer.is_empty() {
            results.push(WebSearchResult {
                title: "DuckDuckGo Instant Answer".to_string(),
                url: duckduckgo_query_url(query),
                snippet: self.answer,
            });
        } else if !self.definition_url.is_empty() && !self.definition.is_empty() {
            results.push(WebSearchResult {
                title: "Definition".to_string(),
                url: self.definition_url,
                snippet: self.definition,
            });
        }

        for topic in self.related_topics {
            collect_duckduckgo_topics(topic, &mut results, max_results);
            if results.len() >= max_results {
                break;
            }
        }
        results.truncate(max_results);
        results
    }
}

fn duckduckgo_query_url(query: &str) -> String {
    let mut url = match reqwest::Url::parse("https://duckduckgo.com/") {
        Ok(url) => url,
        Err(_) => return "https://duckduckgo.com/".to_string(),
    };
    url.query_pairs_mut().append_pair("q", query);
    url.to_string()
}

fn collect_duckduckgo_topics(
    topic: DuckDuckGoTopic,
    results: &mut Vec<WebSearchResult>,
    max_results: usize,
) {
    if results.len() >= max_results {
        return;
    }
    match topic {
        DuckDuckGoTopic::Result(topic) if !topic.url.is_empty() && !topic.text.is_empty() => {
            results.push(WebSearchResult {
                title: topic.text.clone(),
                url: topic.url,
                snippet: topic.text,
            });
        }
        DuckDuckGoTopic::Result(_) => {}
        DuckDuckGoTopic::Group(group) => {
            for topic in group.topics {
                collect_duckduckgo_topics(topic, results, max_results);
                if results.len() >= max_results {
                    break;
                }
            }
        }
    }
}

#[derive(Debug)]
struct ConfiguredProviderBackend {
    name: String,
    backend: Arc<dyn WebSearchBackend>,
}

/// Ordered failover over configured providers. A successful empty response is
/// still a success; failover is reserved for provider availability failures so
/// a valid query is not sent to several services unnecessarily.
#[derive(Debug)]
struct FallbackWebSearchBackend {
    providers: Vec<ConfiguredProviderBackend>,
}

#[async_trait]
impl WebSearchBackend for FallbackWebSearchBackend {
    async fn search(
        &self,
        request: &WebSearchRequest,
    ) -> Result<WebSearchResponse, WebSearchError> {
        let mut failures = Vec::new();
        for (index, provider) in self.providers.iter().enumerate() {
            match provider.backend.search(request).await {
                Ok(response) => return Ok(response),
                Err(error) if error.is_retryable() => {
                    failures.push(format!("{}: {error}", provider.name));
                    if index + 1 < self.providers.len() {
                        tracing::warn!(
                            provider = %provider.name,
                            error = %error,
                            "web search provider failed; trying next configured provider"
                        );
                    }
                }
                Err(error) => {
                    return Err(WebSearchError::Provider {
                        provider: provider.name.clone(),
                        source: Box::new(error),
                    });
                }
            }
        }

        Err(WebSearchError::AllProvidersFailed {
            failures: failures.join("; "),
        })
    }
}

/// A configured web-search tool.
#[derive(Debug)]
pub struct WebSearchTool {
    backend: Arc<dyn WebSearchBackend>,
    default_max_results: usize,
}

type ConfiguredBackend = (Arc<dyn WebSearchBackend>, usize);
type BackendFactory = fn(
    &WebSearchConfig,
    reqwest::Client,
    Option<SecretString>,
    &str,
) -> Result<Arc<dyn WebSearchBackend>, WebSearchError>;

#[derive(Clone, Copy)]
struct BackendSpec {
    factory: BackendFactory,
    default_base_url: &'static str,
    default_api_key_env: Option<&'static str>,
}

fn backend_registry() -> &'static HashMap<&'static str, BackendSpec> {
    static REGISTRY: OnceLock<HashMap<&'static str, BackendSpec>> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        HashMap::from([
            (
                "tavily",
                BackendSpec {
                    factory: build_tavily_backend,
                    default_base_url: "https://api.tavily.com",
                    default_api_key_env: Some("TAVILY_API_KEY"),
                },
            ),
            (
                "brave",
                BackendSpec {
                    factory: build_brave_backend,
                    default_base_url: "https://api.search.brave.com/res/v1",
                    default_api_key_env: Some("BRAVE_SEARCH_API_KEY"),
                },
            ),
            (
                "duckduckgo",
                BackendSpec {
                    factory: build_duckduckgo_backend,
                    default_base_url: "https://api.duckduckgo.com",
                    default_api_key_env: None,
                },
            ),
        ])
    })
}

fn build_tavily_backend(
    config: &WebSearchConfig,
    client: reqwest::Client,
    api_key: Option<SecretString>,
    base_url: &str,
) -> Result<Arc<dyn WebSearchBackend>, WebSearchError> {
    let api_key = api_key.ok_or_else(|| WebSearchError::Configuration {
        message: "Tavily requires an API key".to_string(),
    })?;
    Ok(Arc::new(TavilyBackend::new(
        client,
        api_key,
        base_url,
        Duration::from_secs(config.timeout_secs),
    )?))
}

fn build_brave_backend(
    config: &WebSearchConfig,
    client: reqwest::Client,
    api_key: Option<SecretString>,
    base_url: &str,
) -> Result<Arc<dyn WebSearchBackend>, WebSearchError> {
    let api_key = api_key.ok_or_else(|| WebSearchError::Configuration {
        message: "Brave requires an API key".to_string(),
    })?;
    Ok(Arc::new(BraveBackend::new(
        client,
        api_key,
        base_url,
        Duration::from_secs(config.timeout_secs),
    )?))
}

fn build_duckduckgo_backend(
    config: &WebSearchConfig,
    client: reqwest::Client,
    _api_key: Option<SecretString>,
    base_url: &str,
) -> Result<Arc<dyn WebSearchBackend>, WebSearchError> {
    Ok(Arc::new(DuckDuckGoBackend::new(
        client,
        base_url,
        Duration::from_secs(config.timeout_secs),
    )?))
}

impl WebSearchTool {
    pub fn new(
        backend: Arc<dyn WebSearchBackend>,
        default_max_results: usize,
    ) -> Result<Self, WebSearchError> {
        validate_max_results(default_max_results)?;
        Ok(Self {
            backend,
            default_max_results,
        })
    }
}

impl Named for WebSearchTool {
    fn name(&self) -> &'static str {
        "web_search"
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
struct WebSearchArgs {
    /// The question or terms to search for on the web.
    query: String,
    /// Number of sources to return. Defaults to the configured value.
    max_results: Option<usize>,
    /// Search category, such as `general`, `news`, or `finance`.
    topic: Option<String>,
    /// Relative publication window, such as `day`, `week`, `month`, or `year`.
    time_range: Option<String>,
    /// Restrict results to these domains.
    include_domains: Option<Vec<String>>,
    /// Exclude results from these domains.
    exclude_domains: Option<Vec<String>>,
}

#[async_trait]
impl Tool for WebSearchTool {
    fn description(&self) -> &'static str {
        "Searches the configured web provider and returns source URLs, titles, and snippets. Use the source URLs when grounding claims; the tool does not return a provider-generated answer."
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::to_value(schemars::schema_for!(WebSearchArgs)).unwrap_or_else(|error| {
            tracing::error!(%error, "failed to build web_search schema");
            serde_json::json!({"type": "object"})
        })
    }

    async fn execute(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
        _grant: crate::tools::ExecutionGrant,
    ) -> crate::tools::Result<ToolOutput> {
        let args: WebSearchArgs = serde_json::from_str(raw_args)?;
        let query = args.query.trim();
        if query.is_empty() {
            return Err(crate::tools::ToolError::InvalidArguments(
                "query must not be empty".to_string(),
            ));
        }
        if query.chars().count() > MAX_QUERY_CHARS {
            return Err(crate::tools::ToolError::InvalidArguments(format!(
                "query must be at most {MAX_QUERY_CHARS} characters"
            )));
        }

        let max_results = args.max_results.unwrap_or(self.default_max_results);
        validate_max_results(max_results).map_err(tool_execution_error)?;
        validate_topic(args.topic.as_deref()).map_err(tool_execution_error)?;
        validate_time_range(args.time_range.as_deref()).map_err(tool_execution_error)?;

        let response = self
            .backend
            .search(&WebSearchRequest {
                query: query.to_string(),
                max_results,
                topic: args.topic,
                time_range: args.time_range,
                include_domains: args.include_domains.unwrap_or_default(),
                exclude_domains: args.exclude_domains.unwrap_or_default(),
            })
            .await
            .map_err(|error| crate::tools::ToolError::Execution {
                message: error.to_string(),
            })?;

        let content = render_output(query, response, ctx.policy().max_output_bytes())?;
        Ok(content.into())
    }
}

#[derive(Debug, Serialize)]
struct SearchOutput {
    query: String,
    results: Vec<WebSearchResult>,
    truncated: bool,
}

fn render_output(
    query: &str,
    response: WebSearchResponse,
    output_limit: usize,
) -> crate::tools::Result<String> {
    let total_results = response.results.len();
    let mut results = Vec::new();
    let mut truncated = false;
    for result in response.results {
        let candidate = WebSearchResult {
            title: truncate(&result.title, MAX_TITLE_CHARS),
            url: truncate(&result.url, MAX_URL_CHARS),
            snippet: truncate(&result.snippet, MAX_SNIPPET_CHARS),
        };
        let candidate_output = SearchOutput {
            query: query.to_string(),
            results: results
                .iter()
                .cloned()
                .chain(std::iter::once(candidate.clone()))
                .collect(),
            truncated: false,
        };
        let candidate_bytes = serde_json::to_vec(&candidate_output)?;
        if candidate_bytes.len() > output_limit {
            truncated = true;
            break;
        }
        results.push(candidate);
    }

    if results.len() < total_results {
        truncated = true;
    }
    let output = SearchOutput {
        query: truncate(query, MAX_QUERY_CHARS),
        results,
        truncated,
    };
    let serialized = serde_json::to_string(&output)?;
    if serialized.len() <= output_limit {
        return Ok(serialized);
    }

    // A very small configured budget may not fit even the first result. Keep a
    // valid, bounded envelope rather than returning an unstructured truncation.
    let fallback = SearchOutput {
        query: String::new(),
        results: Vec::new(),
        truncated: true,
    };
    Ok(serde_json::to_string(&fallback)?)
}

fn truncate(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

fn validate_max_results(value: usize) -> Result<(), WebSearchError> {
    if !(1..=MAX_RESULTS).contains(&value) {
        return Err(WebSearchError::Configuration {
            message: format!("max_results must be between 1 and {MAX_RESULTS}"),
        });
    }
    Ok(())
}

fn validate_topic(value: Option<&str>) -> Result<(), WebSearchError> {
    if let Some(value) = value
        && !matches!(value, "general" | "news" | "finance")
    {
        return Err(WebSearchError::Configuration {
            message: format!("unsupported topic {value:?}"),
        });
    }
    Ok(())
}

fn validate_time_range(value: Option<&str>) -> Result<(), WebSearchError> {
    if let Some(value) = value
        && !matches!(
            value,
            "day" | "week" | "month" | "year" | "d" | "w" | "m" | "y"
        )
    {
        return Err(WebSearchError::Configuration {
            message: format!("unsupported time_range {value:?}"),
        });
    }
    Ok(())
}

fn tool_execution_error(error: WebSearchError) -> crate::tools::ToolError {
    crate::tools::ToolError::InvalidArguments(error.to_string())
}

/// Construct the configured backend, if web search is enabled.
pub fn configured_backend(
    config: &WebSearchConfig,
    credentials: &Credentials,
    client: reqwest::Client,
) -> Result<Option<ConfiguredBackend>, WebSearchError> {
    if !config.enabled {
        return Ok(None);
    }
    validate_max_results(config.default_max_results)?;
    if config.timeout_secs == 0 {
        return Err(WebSearchError::Configuration {
            message: "timeout_secs must be positive".to_string(),
        });
    }

    let mut providers = Vec::new();
    let mut first_missing_credential = None;
    for (index, provider) in provider_order(config).into_iter().enumerate() {
        match configure_provider(config, credentials, client.clone(), &provider, index == 0) {
            Ok(provider_backend) => providers.push(provider_backend),
            Err(error @ WebSearchError::MissingCredential { .. }) => {
                tracing::warn!(
                    provider = %provider,
                    error = %error,
                    "web search provider skipped because its credential is unavailable"
                );
                if first_missing_credential.is_none() {
                    first_missing_credential = Some(error);
                }
            }
            Err(error) => return Err(error),
        }
    }

    if providers.is_empty() {
        return Err(first_missing_credential.unwrap_or_else(|| {
            WebSearchError::AllProvidersFailed {
                failures: "no usable providers are configured".to_string(),
            }
        }));
    }

    let backend = Arc::new(FallbackWebSearchBackend { providers });
    Ok(Some((backend, config.default_max_results)))
}

fn provider_order(config: &WebSearchConfig) -> Vec<String> {
    let mut providers = Vec::with_capacity(1 + config.fallback_providers.len());
    providers.push(config.provider.clone());
    for provider in &config.fallback_providers {
        if !providers.iter().any(|configured| configured == provider) {
            providers.push(provider.clone());
        }
    }
    providers
}

fn configure_provider(
    config: &WebSearchConfig,
    credentials: &Credentials,
    client: reqwest::Client,
    provider: &str,
    primary: bool,
) -> Result<ConfiguredProviderBackend, WebSearchError> {
    let spec = backend_registry().get(provider).copied().ok_or_else(|| {
        WebSearchError::UnsupportedProvider {
            provider: provider.to_string(),
        }
    })?;

    let api_key_env = spec.default_api_key_env.map(|default| {
        config
            .api_key_env
            .as_deref()
            .filter(|_| primary)
            .unwrap_or(default)
    });
    if primary && api_key_env.is_some_and(|environment| environment.trim().is_empty()) {
        return Err(WebSearchError::EmptyCredentialEnvironment);
    }
    let api_key = api_key_env
        .map(|environment| {
            std::env::var(environment)
                .ok()
                .filter(|value| !value.trim().is_empty())
                .or_else(|| credentials.get(provider).map(ToOwned::to_owned))
                .ok_or_else(|| WebSearchError::MissingCredential {
                    environment: environment.to_string(),
                })
        })
        .transpose()?;
    let base_url = if primary {
        config.base_url.as_deref().unwrap_or(spec.default_base_url)
    } else {
        spec.default_base_url
    };
    let backend = (spec.factory)(config, client, api_key.map(SecretString::from), base_url)?;
    Ok(ConfiguredProviderBackend {
        name: provider.to_string(),
        backend,
    })
}

/// Return all credential environments that should be removed from child-tool
/// environments, without reading the variables or the credentials themselves.
pub fn credential_environments(config: &WebSearchConfig) -> Vec<String> {
    let mut environments = Vec::new();
    for (index, provider) in provider_order(config).into_iter().enumerate() {
        let Some(spec) = backend_registry().get(provider.as_str()) else {
            continue;
        };
        let Some(default) = spec.default_api_key_env else {
            continue;
        };
        let environment = if index == 0 {
            config.api_key_env.as_deref().unwrap_or(default)
        } else {
            default
        };
        if !environment.trim().is_empty()
            && !environments.iter().any(|existing| existing == environment)
        {
            environments.push(environment.to_string());
        }
    }
    environments
}

/// Return the primary provider's credential environment for compatibility with
/// callers that only need to inspect the selected provider.
pub fn credential_environment(config: &WebSearchConfig) -> Option<String> {
    let spec = backend_registry().get(config.provider.as_str())?;
    let default = spec.default_api_key_env?;
    let environment = config.api_key_env.as_deref().unwrap_or(default);
    (!environment.trim().is_empty()).then(|| environment.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{ExecutionGrant, ExecutionPolicy};
    use tempfile::TempDir;

    #[derive(Debug)]
    struct StubBackend {
        response: WebSearchResponse,
    }

    #[async_trait]
    impl WebSearchBackend for StubBackend {
        async fn search(
            &self,
            _request: &WebSearchRequest,
        ) -> Result<WebSearchResponse, WebSearchError> {
            Ok(self.response.clone())
        }
    }

    #[derive(Debug)]
    struct FailingBackend {
        status: u16,
    }

    #[async_trait]
    impl WebSearchBackend for FailingBackend {
        async fn search(
            &self,
            _request: &WebSearchRequest,
        ) -> Result<WebSearchResponse, WebSearchError> {
            Err(WebSearchError::Http {
                status: self.status,
            })
        }
    }

    fn context(output_limit: usize) -> (TempDir, ExecutionContext) {
        let root = tempfile::tempdir().unwrap();
        let policy =
            ExecutionPolicy::new(Duration::from_secs(5), output_limit, Vec::new()).unwrap();
        let context = ExecutionContext::with_policy(root.path().to_path_buf(), policy);
        (root, context)
    }

    fn tool(response: WebSearchResponse) -> WebSearchTool {
        WebSearchTool::new(Arc::new(StubBackend { response }), 5).unwrap()
    }

    #[tokio::test]
    async fn normalizes_results_and_forwards_tool_arguments() {
        let (_root, context) = context(4_096);
        let tool = tool(WebSearchResponse {
            results: vec![WebSearchResult {
                title: "Rust".to_string(),
                url: "https://www.rust-lang.org".to_string(),
                snippet: "A language empowering everyone.".to_string(),
            }],
        });

        let output = tool
            .execute(
                r#"{"query":"rust","max_results":1,"topic":"general"}"#,
                &context,
                ExecutionGrant::sandboxed(),
            )
            .await
            .unwrap();

        let value: serde_json::Value = serde_json::from_str(&output.content).unwrap();
        assert_eq!(value["query"], "rust");
        assert_eq!(value["results"][0]["title"], "Rust");
        assert_eq!(value["truncated"], false);
    }

    #[tokio::test]
    async fn rejects_empty_and_out_of_range_arguments() {
        let (_root, context) = context(4_096);
        let tool = tool(WebSearchResponse {
            results: Vec::new(),
        });

        let error = tool
            .execute(r#"{"query":"   "}"#, &context, ExecutionGrant::sandboxed())
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            crate::tools::ToolError::InvalidArguments(_)
        ));

        let error = tool
            .execute(
                r#"{"query":"rust","max_results":21}"#,
                &context,
                ExecutionGrant::sandboxed(),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            crate::tools::ToolError::InvalidArguments(_)
        ));
    }

    #[tokio::test]
    async fn respects_the_tool_output_budget() {
        let (_root, context) = context(256);
        let tool = tool(WebSearchResponse {
            results: vec![WebSearchResult {
                title: "A".repeat(512),
                url: "https://example.com".to_string(),
                snippet: "B".repeat(2_000),
            }],
        });

        let output = tool
            .execute(r#"{"query":"rust"}"#, &context, ExecutionGrant::sandboxed())
            .await
            .unwrap();
        assert!(output.content.len() <= 256);
        let value: serde_json::Value = serde_json::from_str(&output.content).unwrap();
        assert_eq!(value["truncated"], true);
    }

    #[tokio::test]
    async fn fallback_tries_the_next_provider_after_a_rate_limit() {
        let backend = FallbackWebSearchBackend {
            providers: vec![
                ConfiguredProviderBackend {
                    name: "brave".to_string(),
                    backend: Arc::new(FailingBackend { status: 429 }),
                },
                ConfiguredProviderBackend {
                    name: "tavily".to_string(),
                    backend: Arc::new(StubBackend {
                        response: WebSearchResponse {
                            results: vec![WebSearchResult {
                                title: "Rust".to_string(),
                                url: "https://www.rust-lang.org".to_string(),
                                snippet: "Rust result".to_string(),
                            }],
                        },
                    }),
                },
            ],
        };

        let response = backend
            .search(&WebSearchRequest {
                query: "rust".to_string(),
                max_results: 1,
                topic: None,
                time_range: None,
                include_domains: Vec::new(),
                exclude_domains: Vec::new(),
            })
            .await
            .unwrap();

        assert_eq!(response.results[0].title, "Rust");
    }

    #[tokio::test]
    async fn fallback_does_not_hide_non_retryable_provider_errors() {
        let backend = FallbackWebSearchBackend {
            providers: vec![
                ConfiguredProviderBackend {
                    name: "brave".to_string(),
                    backend: Arc::new(FailingBackend { status: 400 }),
                },
                ConfiguredProviderBackend {
                    name: "tavily".to_string(),
                    backend: Arc::new(StubBackend {
                        response: WebSearchResponse {
                            results: Vec::new(),
                        },
                    }),
                },
            ],
        };

        let error = backend
            .search(&WebSearchRequest {
                query: "rust".to_string(),
                max_results: 1,
                topic: None,
                time_range: None,
                include_domains: Vec::new(),
                exclude_domains: Vec::new(),
            })
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            WebSearchError::Provider { provider, .. } if provider == "brave"
        ));
    }

    #[tokio::test]
    async fn tavily_backend_sends_typed_request_and_parses_results() {
        use wiremock::matchers::{body_json, header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .and(header("authorization", "Bearer secret"))
            .and(body_json(serde_json::json!({
                "query": "rust",
                "max_results": 2,
                "topic": "news",
                "time_range": "week",
                "include_domains": ["rust-lang.org"],
                "exclude_domains": [],
                "include_answer": false,
                "include_raw_content": false,
                "include_images": false,
                "include_favicon": false
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "query": "rust",
                "results": [{
                    "title": "Rust",
                    "url": "https://rust-lang.org",
                    "content": "Rust news"
                }]
            })))
            .mount(&server)
            .await;

        let backend = TavilyBackend::new(
            reqwest::Client::new(),
            "secret",
            server.uri(),
            Duration::from_secs(5),
        )
        .unwrap();
        let response = backend
            .search(&WebSearchRequest {
                query: "rust".to_string(),
                max_results: 2,
                topic: Some("news".to_string()),
                time_range: Some("week".to_string()),
                include_domains: vec!["rust-lang.org".to_string()],
                exclude_domains: Vec::new(),
            })
            .await
            .unwrap();

        assert_eq!(response.results[0].snippet, "Rust news");
    }

    #[tokio::test]
    async fn brave_backend_sends_web_query_and_parses_results() {
        use wiremock::matchers::{header, method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/web/search"))
            .and(header("x-subscription-token", "secret"))
            .and(query_param(
                "q",
                "rust site:rust-lang.org -site:example.com",
            ))
            .and(query_param("count", "2"))
            .and(query_param("freshness", "pw"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "web": {
                    "results": [{
                        "title": "Rust",
                        "url": "https://www.rust-lang.org",
                        "description": "Rust news"
                    }]
                }
            })))
            .mount(&server)
            .await;

        let backend = BraveBackend::new(
            reqwest::Client::new(),
            "secret",
            server.uri(),
            Duration::from_secs(5),
        )
        .unwrap();
        let response = backend
            .search(&WebSearchRequest {
                query: "rust".to_string(),
                max_results: 2,
                topic: Some("general".to_string()),
                time_range: Some("week".to_string()),
                include_domains: vec!["rust-lang.org".to_string()],
                exclude_domains: vec!["example.com".to_string()],
            })
            .await
            .unwrap();

        assert_eq!(response.results[0].title, "Rust");
        assert_eq!(response.results[0].snippet, "Rust news");
    }

    #[tokio::test]
    async fn brave_backend_uses_news_endpoint_for_news_topic() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/news/search"))
            .and(query_param("q", "rust"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{
                    "title": "Rust news",
                    "url": "https://example.com/rust",
                    "description": "A Rust story"
                }]
            })))
            .mount(&server)
            .await;

        let backend = BraveBackend::new(
            reqwest::Client::new(),
            "secret",
            server.uri(),
            Duration::from_secs(5),
        )
        .unwrap();
        let response = backend
            .search(&WebSearchRequest {
                query: "rust".to_string(),
                max_results: 1,
                topic: Some("news".to_string()),
                time_range: None,
                include_domains: Vec::new(),
                exclude_domains: Vec::new(),
            })
            .await
            .unwrap();

        assert_eq!(response.results[0].title, "Rust news");
    }

    #[tokio::test]
    async fn duckduckgo_backend_parses_abstracts_and_nested_related_topics() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/"))
            .and(query_param("q", "rust"))
            .and(query_param("format", "json"))
            .and(query_param("no_html", "1"))
            .and(query_param("no_redirect", "1"))
            .and(query_param("skip_disambig", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "Heading": "Rust",
                "AbstractText": "Rust is a systems programming language.",
                "AbstractURL": "https://www.rust-lang.org/",
                "RelatedTopics": [
                    {
                        "Text": "Rust language",
                        "FirstURL": "https://en.wikipedia.org/wiki/Rust_(programming_language)"
                    },
                    {
                        "Name": "More",
                        "Topics": [{
                            "Text": "The Rust Book",
                            "FirstURL": "https://doc.rust-lang.org/book/"
                        }]
                    }
                ]
            })))
            .mount(&server)
            .await;

        let backend =
            DuckDuckGoBackend::new(reqwest::Client::new(), server.uri(), Duration::from_secs(5))
                .unwrap();
        let response = backend
            .search(&WebSearchRequest {
                query: "rust".to_string(),
                max_results: 3,
                topic: None,
                time_range: None,
                include_domains: Vec::new(),
                exclude_domains: Vec::new(),
            })
            .await
            .unwrap();

        assert_eq!(response.results.len(), 3);
        assert_eq!(response.results[0].title, "Rust");
        assert_eq!(response.results[1].title, "Rust language");
        assert_eq!(response.results[2].title, "The Rust Book");
    }

    #[tokio::test]
    async fn tavily_errors_do_not_echo_the_api_key() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;

        let backend = TavilyBackend::new(
            reqwest::Client::new(),
            "secret",
            server.uri(),
            Duration::from_secs(5),
        )
        .unwrap();
        let error = backend
            .search(&WebSearchRequest {
                query: "rust".to_string(),
                max_results: 1,
                topic: None,
                time_range: None,
                include_domains: Vec::new(),
                exclude_domains: Vec::new(),
            })
            .await
            .unwrap_err();
        assert!(!error.to_string().contains("secret"));
    }
}
