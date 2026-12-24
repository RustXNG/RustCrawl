//! HTTP bridge to a running RustXNG instance for metasearch and search-and-read.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::doc::{Chunk, ExtractMode, Meta};
use crate::error::{Error, Result};

#[derive(Debug, Clone, Deserialize)]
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meta: Option<Meta>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub chunks: Vec<Chunk>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fetch_error: Option<String>,
}

/// Queries a RustXNG server's `/search?format=json` endpoint.
pub async fn query_rustxng(
    client: &reqwest::Client,
    base_url: &str,
    q: &SearchQuery,
) -> Result<Vec<SearchHit>> {
    let query = q.query.trim();
    if query.is_empty() {
        return Err(Error::InvalidInput("query must not be empty".into()));
    }
    let base = base_url.trim_end_matches('/');
    let mut url = reqwest::Url::parse(&format!("{base}/search"))
        .map_err(|e| Error::InvalidInput(format!("invalid RUSTXNG_URL: {e}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(Error::InvalidInput(
            "RUSTXNG_URL must use http or https".into(),
        ));
    }
    {
        let mut qp = url.query_pairs_mut();
        qp.append_pair("q", query);
        qp.append_pair("format", "json");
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
    }
    let mut req = client.get(url).timeout(Duration::from_secs(15));
    if let Ok(tok) = std::env::var("RUSTXNG_TOKEN")
        && !tok.trim().is_empty()
    {
        req = req.bearer_auth(tok.trim());
    }
    let resp = req
        .send()
        .await
        .map_err(|e| Error::Network(format!("RustXNG query failed: {e}")))?;
    if !resp.status().is_success() {
        return Err(Error::UpstreamStatus {
            status: resp.status().as_u16(),
            retry_after: None,
        });
    }
    let json: Value = resp
        .json()
        .await
        .map_err(|e| Error::ParseLimit(format!("invalid RustXNG JSON: {e}")))?;
    let limit = q.limit.clamp(1, 50);
    let hits = json
        .get("results")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .take(limit)
                .filter_map(|item| {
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
                        score: item.get("score").and_then(Value::as_f64),
                        content: None,
                        meta: None,
                        chunks: Vec::new(),
                        fetch_error: None,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(hits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_query_is_rejected() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let client = reqwest::Client::new();
        let q = SearchQuery {
            query: "   ".into(),
            limit: 5,
            lang: None,
            categories: None,
            time_range: None,
            engines: None,
            safesearch: None,
            fetch_content: false,
            mode: ExtractMode::Markdown,
            only_main: true,
            chunks: false,
            max_bytes: None,
            concurrency: None,
            stream: false,
        };
        let err = rt
            .block_on(query_rustxng(&client, "http://127.0.0.1:9", &q))
            .unwrap_err();
        assert_eq!(err.code(), crate::error::ErrorCode::InvalidInput);
    }
}
