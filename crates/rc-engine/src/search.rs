//! HTTP bridge to a running RustXNG instance for metasearch and search-and-read.

use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::doc::{Chunk, ExtractMode, Meta};
use crate::error::{Error, Result};

const MAX_SEARCH_BODY: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize, Default)]
pub struct SearchQuery {
    pub query: String,
    #[serde(default = "default_limit")]
    pub limit: usize,
    #[serde(default)]
    pub lang: Option<String>,
    #[serde(default)]
    pub categories: Option<String>,
    #[serde(default)]
    pub time_range: Option<String>,
    #[serde(default)]
    pub engines: Option<String>,
    #[serde(default)]
    pub safesearch: Option<u8>,
    #[serde(default)]
    pub pageno: Option<usize>,
    #[serde(default)]
    pub include_domains: Vec<String>,
    #[serde(default)]
    pub exclude_domains: Vec<String>,
    #[serde(default)]
    pub search_mode: Option<String>,
    #[serde(default)]
    pub strategy: Option<String>,
    #[serde(default)]
    pub explain: bool,
    #[serde(default)]
    pub include_evidence: bool,
    #[serde(default)]
    pub fetch_content: bool,
    #[serde(default)]
    pub mode: ExtractMode,
    #[serde(default = "default_true")]
    pub only_main: bool,
    #[serde(default)]
    pub chunks: bool,
    #[serde(default)]
    pub max_bytes: Option<usize>,
    #[serde(default)]
    pub concurrency: Option<usize>,
    #[serde(default)]
    pub stream: bool,
}

fn default_limit() -> usize {
    5
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    pub url: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub engines: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thumbnail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relevance_score: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score_breakdown: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meta: Option<Meta>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub chunks: Vec<Chunk>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fetch_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct SearchResponse {
    pub hits: Vec<SearchHit>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub suggestions: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub corrections: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub answers: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub infoboxes: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unresponsive_engines: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timings: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query_understanding: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub number_of_results: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_used: Option<bool>,
}

/// Treats a mistyped upstream field as absent instead of failing the response.
fn lenient<'de, D, T>(d: D) -> std::result::Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    Ok(T::deserialize(Value::deserialize(d)?).unwrap_or_default())
}

/// Like [`lenient`], but drops only the mistyped array elements.
fn lenient_items<'de, D, T>(d: D) -> std::result::Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let items: Vec<Value> = lenient(d)?;
    Ok(items
        .into_iter()
        .filter_map(|v| T::deserialize(v).ok())
        .collect())
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawHit {
    #[serde(deserialize_with = "lenient")]
    url: Option<String>,
    #[serde(deserialize_with = "lenient")]
    title: Option<String>,
    #[serde(deserialize_with = "lenient")]
    content: Option<String>,
    #[serde(deserialize_with = "lenient")]
    engine: Option<String>,
    #[serde(deserialize_with = "lenient_items")]
    engines: Vec<String>,
    #[serde(deserialize_with = "lenient")]
    category: Option<String>,
    #[serde(rename = "publishedDate", deserialize_with = "lenient")]
    published_date_camel: Option<String>,
    #[serde(deserialize_with = "lenient")]
    published_date: Option<String>,
    #[serde(deserialize_with = "lenient")]
    thumbnail: Option<String>,
    #[serde(deserialize_with = "lenient")]
    score: Option<f64>,
    #[serde(deserialize_with = "lenient")]
    relevance_score: Option<f64>,
    score_breakdown: Option<Value>,
    #[serde(deserialize_with = "lenient")]
    author: Option<String>,
    #[serde(deserialize_with = "lenient")]
    raw_content: Option<String>,
}

impl RawHit {
    fn into_hit(self) -> Option<SearchHit> {
        Some(SearchHit {
            url: self.url.filter(|url| !url.trim().is_empty())?,
            title: self.title.unwrap_or_default(),
            snippet: self.content,
            engine: self.engine,
            engines: self.engines,
            category: self.category,
            published_date: self.published_date_camel.or(self.published_date),
            thumbnail: self.thumbnail.filter(|s| !s.is_empty()),
            score: self.relevance_score.or(self.score),
            relevance_score: self.relevance_score,
            score_breakdown: self.score_breakdown,
            author: self.author,
            content: self.raw_content,
            raw: None,
            meta: None,
            chunks: Vec::new(),
            fetch_error: None,
        })
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawResponse {
    #[serde(deserialize_with = "lenient_items")]
    results: Vec<RawHit>,
    #[serde(deserialize_with = "lenient_items")]
    suggestions: Vec<String>,
    #[serde(deserialize_with = "lenient_items")]
    corrections: Vec<String>,
    #[serde(deserialize_with = "lenient")]
    answers: Vec<Value>,
    #[serde(deserialize_with = "lenient")]
    infoboxes: Vec<Value>,
    #[serde(deserialize_with = "lenient")]
    unresponsive_engines: Vec<Value>,
    timings: Option<Value>,
    query_understanding: Option<Value>,
    #[serde(deserialize_with = "lenient")]
    number_of_results: Option<u64>,
    #[serde(deserialize_with = "lenient")]
    search_mode: Option<String>,
    #[serde(deserialize_with = "lenient")]
    fallback_used: Option<bool>,
}

pub use reqwest::Client as SearchClient;

/// Builds a dedicated client for operator-configured `RUSTXNG_URL` so loopback
/// and internal service hostnames resolve while result fetches remain SSRF-pinned.
pub fn rustxng_client() -> Result<SearchClient> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .connect_timeout(Duration::from_secs(5))
        .user_agent(format!("rustcrawl/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| Error::Network(format!("RustXNG client init failed: {e}")))
}

/// Queries a RustXNG server's `/search?format=json` endpoint with bounded reads.
pub async fn query_rustxng_rich(
    client: &reqwest::Client,
    base_url: &str,
    q: &SearchQuery,
) -> Result<SearchResponse> {
    let query = q.query.trim();
    if query.is_empty() {
        return Err(Error::InvalidInput("query must not be empty".into()));
    }
    let base = base_url.trim_end_matches('/');
    let mut url = reqwest::Url::parse(&format!("{base}/search"))
        .map_err(|_| Error::InvalidInput("invalid RUSTXNG_URL".into()))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(Error::InvalidInput(
            "RUSTXNG_URL must use http or https".into(),
        ));
    }
    {
        let mut qp = url.query_pairs_mut();
        qp.append_pair("q", query);
        qp.append_pair("format", "json");
        // Page bodies are large; request them only when the caller wants content.
        if q.fetch_content {
            qp.append_pair("full", "1");
        }
        qp.append_pair("max_results", &q.limit.clamp(1, 50).to_string());
        if let Some(lang) = q.lang.as_deref().filter(|s| !s.trim().is_empty()) {
            qp.append_pair("language", lang.trim());
        }
        if let Some(cats) = q.categories.as_deref().filter(|s| !s.trim().is_empty()) {
            qp.append_pair("categories", cats.trim());
        }
        if let Some(tr) = q.time_range.as_deref().filter(|s| !s.trim().is_empty()) {
            qp.append_pair("time_range", tr.trim());
        }
        if let Some(eng) = q.engines.as_deref().filter(|s| !s.trim().is_empty()) {
            qp.append_pair("engines", eng.trim());
        }
        if let Some(ss) = q.safesearch {
            qp.append_pair("safesearch", &ss.min(2).to_string());
        }
        if let Some(p) = q.pageno.filter(|&n| n >= 1) {
            qp.append_pair("pageno", &p.min(20).to_string());
        }
        if let Some(sm) = q.search_mode.as_deref().filter(|s| !s.trim().is_empty()) {
            qp.append_pair("mode", sm.trim());
        }
        if let Some(st) = q.strategy.as_deref().filter(|s| !s.trim().is_empty()) {
            qp.append_pair("strategy", st.trim());
        }
        if q.explain {
            qp.append_pair("explain", "1");
        }
        if q.include_evidence {
            qp.append_pair("include_evidence", "1");
        }
        if !q.include_domains.is_empty() {
            qp.append_pair("include_domains", &q.include_domains.join(","));
        }
        if !q.exclude_domains.is_empty() {
            qp.append_pair("exclude_domains", &q.exclude_domains.join(","));
        }
    }
    let mut req = client.get(url).timeout(Duration::from_secs(15));
    if let Ok(tok) = std::env::var("RUSTXNG_TOKEN")
        && !tok.trim().is_empty()
    {
        req = req.bearer_auth(tok.trim());
    }
    let mut resp = req.send().await.map_err(|e| {
        if e.is_timeout() {
            Error::Timeout(15_000)
        } else {
            Error::Network("RustXNG upstream request failed".into())
        }
    })?;
    if !resp.status().is_success() {
        return Err(Error::UpstreamStatus {
            status: resp.status().as_u16(),
            retry_after: None,
        });
    }
    if let Some(len) = resp.content_length()
        && len as usize > MAX_SEARCH_BODY
    {
        return Err(Error::BodyLimit("RustXNG response exceeds 4 MiB".into()));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|_| Error::Network("RustXNG response stream failed".into()))?
    {
        if buf.len().saturating_add(chunk.len()) > MAX_SEARCH_BODY {
            return Err(Error::BodyLimit("RustXNG response exceeds 4 MiB".into()));
        }
        buf.extend_from_slice(&chunk);
    }
    let raw: RawResponse = serde_json::from_slice(&buf)
        .map_err(|_| Error::ParseLimit("invalid RustXNG JSON".into()))?;
    let hits = raw
        .results
        .into_iter()
        .filter_map(RawHit::into_hit)
        .take(q.limit.clamp(1, 50))
        .collect();
    Ok(SearchResponse {
        hits,
        suggestions: raw.suggestions,
        corrections: raw.corrections,
        answers: raw.answers,
        infoboxes: raw.infoboxes,
        unresponsive_engines: raw.unresponsive_engines,
        timings: raw.timings,
        query_understanding: raw.query_understanding,
        number_of_results: raw.number_of_results,
        search_mode: raw.search_mode,
        fallback_used: raw.fallback_used,
    })
}

pub async fn query_rustxng(
    client: &reqwest::Client,
    base_url: &str,
    q: &SearchQuery,
) -> Result<Vec<SearchHit>> {
    Ok(query_rustxng_rich(client, base_url, q).await?.hits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_query_is_rejected() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let client = rustxng_client().unwrap();
        let q = SearchQuery {
            query: "   ".into(),
            ..Default::default()
        };
        let err = rt
            .block_on(query_rustxng(&client, "http://127.0.0.1:9", &q))
            .unwrap_err();
        assert_eq!(err.code(), crate::error::ErrorCode::InvalidInput);
    }

    #[tokio::test]
    async fn parses_typed_results_and_requests_full_only_for_content() {
        use axum::{Router, extract::RawQuery, routing::get};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().route(
            "/search",
            get(|RawQuery(query): RawQuery| async move {
                serde_json::json!({
                    "results": [
                        { "title": "no url" },
                        { "url": "   " },
                        { "url": "https://a/", "title": 7, "content": "snip",
                          "engines": ["x", 1], "publishedDate": "2026", "score": "high",
                          "relevance_score": 0.5, "thumbnail": "" },
                        "junk",
                        { "url": "https://b/" },
                    ],
                    "suggestions": ["s", null],
                    "answers": "not-a-list",
                    "search_mode": query,
                })
                .to_string()
            }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = rustxng_client().unwrap();
        for fetch_content in [false, true] {
            let q = SearchQuery {
                query: "q".into(),
                limit: 1,
                fetch_content,
                ..Default::default()
            };
            let res = query_rustxng_rich(&client, &base, &q).await.unwrap();
            let sent = res.search_mode.unwrap();
            assert_eq!(sent.contains("full=1"), fetch_content, "{sent}");
            assert_eq!(res.hits.len(), 1);
            let hit = &res.hits[0];
            assert_eq!((hit.url.as_str(), hit.title.as_str()), ("https://a/", ""));
            let mut encoded = serde_json::to_value(hit).unwrap();
            assert!(encoded.get("raw").is_none());
            let mut decoded: SearchHit = serde_json::from_value(encoded.clone()).unwrap();
            decoded.raw = Some("<p>article</p>".into());
            encoded["raw"] = Value::from("<p>article</p>");
            assert_eq!(serde_json::to_value(decoded).unwrap(), encoded);
            assert_eq!(hit.snippet.as_deref(), Some("snip"));
            assert_eq!(hit.engines, ["x"]);
            assert_eq!(hit.published_date.as_deref(), Some("2026"));
            assert_eq!((hit.score, hit.thumbnail.as_deref()), (Some(0.5), None));
            assert_eq!(res.suggestions, ["s"]);
            assert!(res.answers.is_empty());
        }
    }
}
