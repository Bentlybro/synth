use crate::cache::CacheManager;
use crate::models::{ScrapedPage, Source};
use crate::shared::{cache_key, cache_key_multi};
use anyhow::{Context, Result};
use reqwest::{Client, RequestBuilder, Url};
use serde::{Deserialize, Serialize};
use tracing::info;

pub struct LLMAnalyzer {
    client: Client,
    provider: Provider,
    model: String,
}

enum Provider {
    Anthropic { key: String },
    Compatible { endpoint: Url, key: Option<String> },
}

#[derive(Debug, Serialize)]
struct ChatRequest {
    model: String,
    max_tokens: u32,
    messages: Vec<ChatMessage>,
}

#[derive(Debug, Serialize)]
struct ChatMessage {
    role: String,
    content: String,
}

#[derive(Debug, Deserialize)]
struct ClaudeResponse {
    content: Vec<ClaudeContent>,
}

#[derive(Debug, Deserialize)]
struct ClaudeContent {
    text: String,
}

impl LLMAnalyzer {
    pub fn from_env() -> Result<Self> {
        Self::configure(|name| std::env::var(name).ok().filter(|s| !s.trim().is_empty()))
    }

    fn configure(get: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let name = get("LLM_PROVIDER").unwrap_or_else(|| "anthropic".into());
        let mut builder = Client::builder().redirect(reqwest::redirect::Policy::none());
        let (provider, model) = match name.trim().to_ascii_lowercase().as_str() {
            "anthropic" => (
                Provider::Anthropic {
                    key: get("ANTHROPIC_API_KEY")
                        .context("ANTHROPIC_API_KEY is required for Claude")?,
                },
                "claude-sonnet-4-20250514".to_string(),
            ),
            "openai" | "local" => {
                let base = get("OPENAI_API_BASE")
                    .context("Set OPENAI_API_BASE including the API version path")?;
                let model = get("LLM_MODEL")
                    .context("Set LLM_MODEL to a chat model served by this endpoint")?;
                let mut endpoint = Url::parse(base.trim().trim_end_matches('/'))
                    .context("Invalid OPENAI_API_BASE")?;
                let local = match endpoint.host() {
                    Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                    Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                    Some(url::Host::Domain("localhost")) => true,
                    _ => false,
                };
                anyhow::ensure!(
                    endpoint.has_host()
                        && (endpoint.scheme() == "https" || (local && endpoint.scheme() == "http"))
                        && endpoint.username().is_empty()
                        && endpoint.password().is_none()
                        && endpoint.query().is_none()
                        && endpoint.fragment().is_none(),
                    "OPENAI_API_BASE must be HTTPS or loopback HTTP without credentials, query or fragment"
                );
                anyhow::ensure!(
                    local || !name.trim().eq_ignore_ascii_case("local"),
                    "Use a loopback address with LLM_PROVIDER=local"
                );
                if local {
                    builder = builder.no_proxy();
                }
                endpoint
                    .path_segments_mut()
                    .map_err(|_| anyhow::anyhow!("Invalid API path"))?
                    .pop_if_empty()
                    .extend(["chat", "completions"]);
                (
                    Provider::Compatible {
                        endpoint,
                        key: get("LLM_API_KEY"),
                    },
                    model,
                )
            }
            _ => anyhow::bail!("LLM_PROVIDER must be anthropic, openai or local"),
        };
        let client = builder.build()?;
        Ok(Self {
            client,
            provider,
            model,
        })
    }

    fn analysis_key(&self, url: &str, query: &str) -> String {
        match &self.provider {
            // Keep existing Claude cache entries usable.
            Provider::Anthropic { .. } => cache_key_multi(&[url, query]),
            Provider::Compatible { endpoint, .. } => {
                cache_key(&(endpoint.as_str(), &self.model, url, query))
            }
        }
    }

    /// Analyze a single page and extract key information with caching
    pub async fn analyze_page(
        &self,
        page: &ScrapedPage,
        query: &str,
        cache: &CacheManager,
    ) -> Result<Source> {
        let cache_key = self.analysis_key(&page.url, query);

        // Check cache first (24 hour TTL)
        if let Some(cached_source) = cache.get::<Source>("llm", &cache_key, 24).await {
            info!("LLM cache HIT: {} + query", page.url);
            return Ok(cached_source);
        }

        info!("LLM cache MISS, analyzing: {}", page.url);
        let prompt = format!(
            r#"You are analyzing a web page to answer the query: "{}"

Page Title: {}
URL: {}
Content: {}

Extract the following in JSON format:
{{
  "key_facts": ["fact1", "fact2", ...],
  "quotes": ["direct quote 1", "direct quote 2", ...],
  "confidence": 0.0-1.0
}}

Only include information directly relevant to the query. Use direct quotes from the content.
Confidence should reflect how well this page answers the query."#,
            query, page.title, page.url, page.content
        );

        let response = self.complete(&prompt).await?;

        // Extract JSON from response (handle markdown code blocks)
        let json_str = if response.contains("```json") {
            // Extract from markdown code block
            response
                .split("```json")
                .nth(1)
                .and_then(|s| s.split("```").next())
                .unwrap_or(&response)
                .trim()
        } else if response.contains("```") {
            // Generic code block
            response
                .split("```")
                .nth(1)
                .and_then(|s| s.split("```").next())
                .unwrap_or(&response)
                .trim()
        } else {
            response.trim()
        };

        // Parse JSON from response
        let parsed: serde_json::Value =
            serde_json::from_str(json_str).context("Failed to parse the page analysis as JSON")?;

        let source = Source {
            url: page.url.clone(),
            title: page.title.clone(),
            key_facts: parsed["key_facts"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default(),
            quotes: parsed["quotes"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default(),
            confidence: parsed["confidence"].as_f64().map(|f| f as f32),
        };

        // Store in cache
        cache.put("llm", &cache_key, &source).await.ok();

        Ok(source)
    }

    /// Synthesize information from multiple sources
    pub async fn synthesize(&self, query: &str, sources: &[Source]) -> Result<String> {
        let sources_text = sources
            .iter()
            .enumerate()
            .map(|(i, source)| {
                format!(
                    "Source {}: {}\nKey facts:\n{}\n\nQuotes:\n{}\n",
                    i + 1,
                    source.url,
                    source.key_facts.join("\n- "),
                    source
                        .quotes
                        .iter()
                        .map(|q| format!("\"{}\"", q))
                        .collect::<Vec<_>>()
                        .join("\n- ")
                )
            })
            .collect::<Vec<_>>()
            .join("\n---\n\n");

        let prompt = format!(
            r#"You are synthesizing information from multiple web sources to answer the query: "{}"

Sources:
{}

Provide a comprehensive answer that:
1. Directly answers the query
2. Combines information from multiple sources
3. Cites sources using [Source N] notation
4. Identifies agreements and disagreements between sources
5. Uses direct quotes where appropriate

Be concise but thorough. Focus on accuracy and clarity."#,
            query, sources_text
        );

        self.complete(&prompt).await
    }

    fn request(&self, prompt: &str) -> RequestBuilder {
        let request = ChatRequest {
            model: self.model.clone(),
            max_tokens: 4096,
            messages: vec![ChatMessage {
                role: "user".to_string(),
                content: prompt.to_string(),
            }],
        };

        let builder = match &self.provider {
            Provider::Anthropic { key } => self
                .client
                .post("https://api.anthropic.com/v1/messages")
                .header("x-api-key", key)
                .header("anthropic-version", "2023-06-01"),
            Provider::Compatible { endpoint, key } => {
                let builder = self.client.post(endpoint.clone());
                match key {
                    Some(key) => builder.bearer_auth(key),
                    None => builder,
                }
            }
        };
        builder.json(&request)
    }

    async fn complete(&self, prompt: &str) -> Result<String> {
        let response = self
            .request(prompt)
            .send()
            .await
            .context("LLM request failed")?;
        anyhow::ensure!(
            response.status().is_success(),
            "LLM returned HTTP {}",
            response.status()
        );

        let text = match self.provider {
            Provider::Anthropic { .. } => response
                .json::<ClaudeResponse>()
                .await?
                .content
                .into_iter()
                .next()
                .map(|block| block.text),
            Provider::Compatible { .. } => {
                let body: serde_json::Value = response.json().await?;
                body["choices"][0]["message"]["content"]
                    .as_str()
                    .map(str::to_owned)
            }
        };
        text.filter(|s| !s.trim().is_empty())
            .context("LLM returned no text")
    }
}

#[cfg(test)]
mod tests;
