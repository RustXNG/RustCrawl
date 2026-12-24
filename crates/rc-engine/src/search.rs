//! HTTP bridge to a running RustXNG instance for metasearch and search-and-read.

use std::time::Duration;

use serde::{Deserialize, Serialize};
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
        qp.append_pair("full", "1");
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
    let json: Value = serde_json::from_slice(&buf)
        .map_err(|_| Error::ParseLimit("invalid RustXNG JSON".into()))?;
    let limit = q.limit.clamp(1, 50);
    let hits = json
        .get("results")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .take(limit)
                .filter_map(|item| {
                    let engines = item
                        .get("engines")
                        .and_then(Value::as_array)
                        .map(|ea| {
                            ea.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_string)
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    Some(SearchHit {
                        url: item.get("url")?.as_str()?.to_string(),
                        title: item
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .into(),
                        snippet: item
                            .get("content")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        engine: item
                            .get("engine")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        engines,
                        category: item
                            .get("category")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        published_date: item
                            .get("publishedDate")
                            .or_else(|| item.get("published_date"))
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        thumbnail: item
                            .get("thumbnail")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string),
                        score: item
                            .get("relevance_score")
                            .or_else(|| item.get("score"))
                            .and_then(Value::as_f64),
                        relevance_score: item.get("relevance_score").and_then(Value::as_f64),
                        score_breakdown: item.get("score_breakdown").cloned(),
                        author: item
                            .get("author")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        content: item
                            .get("raw_content")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        meta: None,
                        chunks: Vec::new(),
                        fetch_error: None,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let str_vec = |key: &str| -> Vec<String> {
        json.get(key)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let val_vec = |key: &str| -> Vec<Value> {
        json.get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    Ok(SearchResponse {
        hits,
        suggestions: str_vec("suggestions"),
        corrections: str_vec("corrections"),
        answers: val_vec("answers"),
        infoboxes: val_vec("infoboxes"),
        unresponsive_engines: val_vec("unresponsive_engines"),
        timings: json.get("timings").cloned(),
        query_understanding: json.get("query_understanding").cloned(),
        number_of_results: json.get("number_of_results").and_then(Value::as_u64),
        search_mode: json
            .get("search_mode")
            .and_then(Value::as_str)
            .map(str::to_string),
        fallback_used: json.get("fallback_used").and_then(Value::as_bool),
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
}
