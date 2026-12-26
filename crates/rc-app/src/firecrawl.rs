//! Optional Firecrawl v1 drop-in adapter mounted under `/v1/*`.
//! Reuses RustCrawl's native SSRF-pinned engine, auth, and run-store budgets.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::Json;
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures::stream::{FuturesUnordered, StreamExt};
use rc_engine::crawl::{CrawlOpts, PageResult, run_crawl};
use rc_engine::doc::{Document, ExtractMode};
use rc_engine::runs::{RunFinishGuard, RunKind, RunState, WebhookTarget, fire_webhook};
use rc_engine::search::{SearchQuery, query_rustxng_rich};
use rc_engine::sitemap::{DiscoverOpts, discover_site};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::api::{FetchReq, PageQuery, auth_guard, err_resp, fetch_doc, map_err, validate_crawl};
use crate::state::AppState;

const MAX_BATCH: usize = 256;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/scrape", post(scrape))
        .route("/v1/batch/scrape", post(batch_scrape))
        .route(
            "/v1/batch/scrape/{id}",
            get(batch_status).delete(job_cancel),
        )
        .route("/v1/crawl", post(crawl))
        .route("/v1/crawl/{id}", get(crawl_status).delete(job_cancel))
        .route("/v1/map", post(map_site))
        .route("/v1/search", post(search))
        .route("/v1/extract", post(extract))
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScrapeOptions {
    #[serde(default)]
    formats: Vec<FormatSpec>,
    #[serde(default = "yes")]
    only_main_content: bool,
    #[serde(default)]
    headers: HashMap<String, String>,
    #[serde(default)]
    include_tags: Vec<String>,
    #[serde(default)]
    exclude_tags: Vec<String>,
    timeout: Option<u64>,
    wait_for: Option<u64>,
    #[serde(default)]
    actions: Vec<Value>,
}

/// A `formats` entry: `"markdown"` or `{"type": "markdown", ...}`.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum FormatSpec {
    Name(String),
    Object {
        #[serde(rename = "type")]
        kind: String,
    },
}

impl FormatSpec {
    fn name(&self) -> &str {
        match self {
            Self::Name(name) | Self::Object { kind: name } => name,
        }
    }
}

impl ScrapeOptions {
    fn format_names(&self) -> Vec<String> {
        self.formats.iter().map(|f| f.name().to_string()).collect()
    }
}

fn yes() -> bool {
    true
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScrapeReq {
    url: String,
    #[serde(flatten)]
    opts: ScrapeOptions,
}

fn mode_for_formats(formats: &[String]) -> ExtractMode {
    if formats.iter().any(|f| f == "rawHtml" || f == "html") {
        ExtractMode::Full
    } else {
        ExtractMode::Markdown
    }
}

fn doc_to_firecrawl(doc: &Document, formats: &[String], warnings: &[String]) -> Value {
    let want_all = formats.is_empty();
    let want_md = want_all || formats.iter().any(|f| f == "markdown");
    let want_html = formats.iter().any(|f| f == "html" || f == "rawHtml");
    let want_links = formats.iter().any(|f| f == "links");

    let mut data = serde_json::Map::new();
    if want_md {
        data.insert("markdown".into(), json!(doc.content));
    }
    if want_html && let Some(raw) = &doc.raw {
        if formats.iter().any(|f| f == "rawHtml") {
            data.insert("rawHtml".into(), json!(raw));
        }
        if formats.iter().any(|f| f == "html") {
            data.insert("html".into(), json!(raw));
        }
    }
    if want_links {
        data.insert("links".into(), json!(doc.links));
    }
    if !doc.json_ld.is_empty() {
        data.insert("jsonLd".into(), json!(doc.json_ld));
    }
    let mut meta = serde_json::Map::new();
    meta.insert("sourceURL".into(), json!(doc.url));
    if let Some(s) = doc.meta.status {
        meta.insert("statusCode".into(), json!(s));
    }
    if let Some(t) = &doc.meta.title {
        meta.insert("title".into(), json!(t));
    }
    if let Some(d) = &doc.meta.description {
        meta.insert("description".into(), json!(d));
    }
    if let Some(l) = &doc.meta.lang {
        meta.insert("language".into(), json!(l));
    }
    if let Some(i) = &doc.meta.image {
        meta.insert("ogImage".into(), json!(i));
    }
    if let Some(ct) = &doc.meta.content_type {
        meta.insert("contentType".into(), json!(ct));
    }
    if doc.spa_hint {
        meta.insert("spaHint".into(), json!(true));
    }
    meta.insert("xxh64".into(), json!(doc.xxh64));
    meta.insert("simhash64".into(), json!(doc.simhash64));
    data.insert("metadata".into(), Value::Object(meta));
    let mut all_warnings: Vec<&str> = warnings.iter().map(String::as_str).collect();
    if doc.spa_hint {
        all_warnings.push("page appears to require JavaScript rendering (spaHint=true)");
    }
    if !all_warnings.is_empty() {
        data.insert("warning".into(), json!(all_warnings.join("; ")));
    }
    Value::Object(data)
}

fn unsupported_warnings(opts: &ScrapeOptions) -> Vec<String> {
    let mut w: Vec<String> = Vec::new();
    for format in &opts.formats {
        let warning = match format.name() {
            "markdown" | "html" | "rawHtml" | "links" | "changeTracking" => continue,
            "screenshot" | "screenshot@fullPage" => {
                "screenshot format is not supported without a headless browser".into()
            }
            // Capped because the warning is repeated on every result.
            other => format!("format {other:.32?} is not supported and was ignored"),
        };
        if w.len() < 8 && !w.contains(&warning) {
            w.push(warning);
        }
    }
    if !opts.actions.is_empty() || opts.wait_for.unwrap_or(0) > 0 {
        w.push("browser actions and waitFor are ignored by the static zero-DOM engine".into());
    }
    w
}

async fn scrape(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ScrapeReq>,
) -> Response {
    if let Some(r) = auth_guard(&state, &headers) {
        return r;
    }
    state.counters.fetch_total.fetch_add(1, Ordering::Relaxed);
    let warnings = unsupported_warnings(&req.opts);
    let formats = req.opts.format_names();
    let mut fr = FetchReq {
        url: req.url,
        mode: mode_for_formats(&formats),
        only_main: req.opts.only_main_content,
        chunks: false,
        max_bytes: None,
        timeout_ms: req.opts.timeout,
        ignore_robots: None,
        headers: req.opts.headers,
        include_tags: req.opts.include_tags,
        exclude_tags: req.opts.exclude_tags,
        if_none_match: None,
        if_modified_since: None,
    };
    let track = formats.iter().any(|f| f == "changeTracking");
    if track {
        let (etag, lm) = state.watches.validators(&fr.url, fr.only_main);
        fr.if_none_match = etag;
        fr.if_modified_since = lm;
    }
    match fetch_doc(&state, &fr).await {
        Ok((doc, _, true)) => {
            let mut data = doc_to_firecrawl(&doc, &formats, &warnings);
            if track {
                data["changeTracking"] = json!({
                    "changeStatus": "same",
                    "notModified": true,
                });
            }
            Json(json!({ "success": true, "data": data })).into_response()
        }
        Ok((doc, _, false)) => {
            let mut data = doc_to_firecrawl(&doc, &formats, &warnings);
            if track {
                let diff = state.watches.record_with_validators(
                    &doc.url,
                    req.opts.only_main_content,
                    &doc.xxh64,
                    &doc.sha256,
                    &doc.content,
                    doc.meta.etag.clone(),
                    doc.meta.last_modified.clone(),
                );
                let change_status = match diff.status {
                    rc_engine::DiffStatus::FirstSeen => "new",
                    rc_engine::DiffStatus::Unchanged => "same",
                    rc_engine::DiffStatus::Changed => "changed",
                };
                data["changeTracking"] = json!({
                    "previousScrapeAt": diff.previous_at,
                    "changeStatus": change_status,
                    "hammingDistance": diff.hamming_distance,
                    "diff": diff.diff,
                });
            }
            Json(json!({ "success": true, "data": data })).into_response()
        }
        Err(e) => {
            state.counters.fetch_errors.fetch_add(1, Ordering::Relaxed);
            let (st, code, msg) = map_err(&e);
            (
                st,
                Json(json!({ "success": false, "code": code, "error": msg })),
            )
                .into_response()
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BatchScrapeReq {
    urls: Vec<String>,
    #[serde(flatten)]
    opts: ScrapeOptions,
    webhook: Option<WebhookTarget>,
}

async fn batch_scrape(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<BatchScrapeReq>,
) -> Response {
    if let Some(r) = auth_guard(&state, &headers) {
        return r;
    }
    if req.urls.is_empty() || req.urls.len() > MAX_BATCH {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "success": false,
                "error": format!("urls must contain 1..={MAX_BATCH} items")
            })),
        )
            .into_response();
    }
    let total = req.urls.len();
    let Some((id, cancel)) = state.runs.try_create(RunKind::Batch, total) else {
        return err_resp(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "run capacity exhausted",
        );
    };
    state.counters.batch_total.fetch_add(1, Ordering::Relaxed);
    let run_id = id.clone();
    let st = state.clone();
    let formats = req.opts.format_names();
    let warnings = unsupported_warnings(&req.opts);
    let mode = mode_for_formats(&formats);
    let only_main = req.opts.only_main_content;
    let timeout_ms = req.opts.timeout;
    let custom_headers = req.opts.headers;
    let guard = RunFinishGuard::new(state.runs.clone(), id.clone());
    tokio::spawn(async move {
        let sem = Arc::new(tokio::sync::Semaphore::new(8));
        let mut futs = FuturesUnordered::new();
        for url in req.urls {
            let s = st.clone();
            let sem_c = sem.clone();
            let c = cancel.clone();
            let hdrs = custom_headers.clone();
            futs.push(async move {
                if c.load(Ordering::Relaxed) {
                    return None;
                }
                let Ok(_p) = sem_c.acquire_owned().await else {
                    return None;
                };
                if c.load(Ordering::Relaxed) {
                    return None;
                }
                let fr = FetchReq {
                    url: url.clone(),
                    mode,
                    only_main,
                    chunks: false,
                    max_bytes: None,
                    timeout_ms,
                    ignore_robots: None,
                    headers: hdrs,
                    include_tags: Vec::new(),
                    exclude_tags: Vec::new(),
                    if_none_match: None,
                    if_modified_since: None,
                };
                Some((url, fetch_doc(&s, &fr).await))
            });
        }
        while let Some(res) = futs.next().await {
            let Some((url, out)) = res else { break };
            match out {
                Ok((doc, _, _)) => st
                    .runs
                    .push_item(&run_id, doc_to_firecrawl(&doc, &formats, &warnings)),
                Err(e) => {
                    let (_, code, msg) = map_err(&e);
                    st.runs
                        .push_error(&run_id, json!({ "url": url, "code": code, "error": msg }));
                }
            }
        }
        let cancelled = cancel.load(Ordering::Relaxed);
        let final_state = if cancelled {
            RunState::Cancelled
        } else {
            RunState::Done
        };
        guard.finish(final_state, total);
        if let Some(wh) = req.webhook
            && let Some(snap) = st.runs.get_page(&run_id, 0, 50)
        {
            let ev = if cancelled {
                "batch_scrape.failed"
            } else {
                "batch_scrape.completed"
            };
            fire_webhook(st.client.http(), &wh, ev, &json!(snap)).await;
        }
    });
    Json(json!({
        "success": true,
        "id": id,
        "url": format!("/v1/batch/scrape/{id}"),
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CrawlReq {
    url: String,
    #[serde(default = "default_limit")]
    limit: usize,
    #[serde(default = "default_depth")]
    max_depth: usize,
    #[serde(default)]
    include_paths: Vec<String>,
    #[serde(default)]
    exclude_paths: Vec<String>,
    #[serde(default)]
    allow_subdomains: bool,
    #[serde(default)]
    allow_external_links: bool,
    #[serde(default)]
    ignore_sitemap: bool,
    #[serde(default)]
    scrape_options: ScrapeOptions,
    webhook: Option<WebhookTarget>,
}

fn default_limit() -> usize {
    25
}
fn default_depth() -> usize {
    2
}

async fn crawl(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CrawlReq>,
) -> Response {
    if let Some(r) = auth_guard(&state, &headers) {
        return r;
    }
    let formats = req.scrape_options.format_names();
    let warnings = unsupported_warnings(&req.scrape_options);
    let opts = CrawlOpts {
        pages: req.limit,
        depth: req.max_depth,
        mode: mode_for_formats(&formats),
        only_main: req.scrape_options.only_main_content,
        include: req.include_paths,
        exclude: req.exclude_paths,
        allow_subdomains: req.allow_subdomains,
        allow_external: req.allow_external_links,
        use_sitemaps: !req.ignore_sitemap,
        ..Default::default()
    };
    if let Err(e) = validate_crawl(&req.url, &opts) {
        let (st, code, msg) = map_err(&e);
        return (
            st,
            Json(json!({ "success": false, "code": code, "error": msg })),
        )
            .into_response();
    }
    let Some((id, cancel)) = state.runs.try_create(RunKind::Crawl, opts.pages) else {
        return err_resp(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "run capacity exhausted",
        );
    };
    state.counters.crawl_total.fetch_add(1, Ordering::Relaxed);
    let run_id = id.clone();
    let st = state.clone();
    let seed = req.url;
    let guard = RunFinishGuard::new(state.runs.clone(), id.clone());
    tokio::spawn(async move {
        let (tx, mut rx) = mpsc::channel::<PageResult>(64);
        let st_rx = st.clone();
        let id_rx = run_id.clone();
        let forwarder = tokio::spawn(async move {
            while let Some(item) = rx.recv().await {
                match item {
                    PageResult::Ok { doc, .. } => {
                        st_rx
                            .runs
                            .push_item(&id_rx, doc_to_firecrawl(&doc, &formats, &warnings));
                    }
                    PageResult::Error {
                        url,
                        depth,
                        code,
                        message,
                    } => {
                        st_rx.runs.push_error(
                            &id_rx,
                            json!({ "url": url, "depth": depth, "code": code, "error": message }),
                        );
                    }
                    PageResult::Duplicate { .. } => {}
                }
            }
        });
        let result = run_crawl(&st.client, &seed, &opts, cancel.clone(), tx).await;
        let _ = forwarder.await;
        match result {
            Ok(summary) => {
                let cancelled = cancel.load(Ordering::Relaxed);
                let final_state = if cancelled {
                    RunState::Cancelled
                } else {
                    RunState::Done
                };
                guard.finish(final_state, summary.fetched);
                if let Some(wh) = req.webhook {
                    let ev = if cancelled {
                        "crawl.failed"
                    } else {
                        "crawl.completed"
                    };
                    fire_webhook(st.client.http(), &wh, ev, &json!(summary)).await;
                }
            }
            Err(e) => {
                let (_, code, msg) = map_err(&e);
                st.runs
                    .push_error(&run_id, json!({ "url": seed, "code": code, "error": msg }));
                guard.finish(RunState::Failed, 0);
            }
        }
    });
    Json(json!({
        "success": true,
        "id": id,
        "url": format!("/v1/crawl/{id}"),
    }))
    .into_response()
}

fn format_job_status(
    state: &AppState,
    headers: &HeaderMap,
    id: &str,
    q: &PageQuery,
    base: &str,
) -> Response {
    if let Some(r) = auth_guard(state, headers) {
        return r;
    }
    let offset = q.offset.unwrap_or(0);
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    let Some(snap) = state.runs.get_page(id, offset, limit) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "success": false, "error": "job not found" })),
        )
            .into_response();
    };
    let status = match snap.state {
        RunState::Running => "scraping",
        RunState::Done => "completed",
        RunState::Failed => "failed",
        RunState::Cancelled => "cancelled",
    };
    let next = if offset + snap.items.len() < snap.count {
        Some(format!(
            "{base}/{id}?offset={}&limit={limit}",
            offset + snap.items.len()
        ))
    } else {
        None
    };
    let mut obj = json!({
        "success": true,
        "status": status,
        "total": snap.total,
        "completed": snap.count,
        "data": snap.items,
        "errors": snap.errors,
        "truncated": snap.truncated,
    });
    if let Some(n) = next {
        obj["next"] = json!(n);
    }
    Json(obj).into_response()
}

async fn batch_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<PageQuery>,
) -> Response {
    format_job_status(&state, &headers, &id, &q, "/v1/batch/scrape")
}

async fn crawl_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<PageQuery>,
) -> Response {
    format_job_status(&state, &headers, &id, &q, "/v1/crawl")
}

async fn job_cancel(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Some(r) = auth_guard(&state, &headers) {
        return r;
    }
    if state.runs.cancel(&id) {
        Json(json!({ "status": "cancelled" })).into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(json!({ "success": false, "error": "job not found" })),
        )
            .into_response()
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MapReq {
    url: String,
    search: Option<String>,
    limit: Option<usize>,
    #[serde(default)]
    include_subdomains: bool,
    #[serde(default)]
    ignore_sitemap: bool,
}

async fn map_site(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<MapReq>,
) -> Response {
    if let Some(r) = auth_guard(&state, &headers) {
        return r;
    }
    state
        .counters
        .discover_total
        .fetch_add(1, Ordering::Relaxed);
    let opts = DiscoverOpts {
        limit: req.limit.unwrap_or(5_000),
        filter: req.search,
        include_subdomains: req.include_subdomains,
        skip_sitemaps: req.ignore_sitemap,
        respect_robots: None,
    };
    match discover_site(&state.client, &req.url, &opts).await {
        Ok(report) => {
            let links: Vec<String> = report.urls.into_iter().map(|u| u.url).collect();
            Json(json!({ "success": true, "links": links })).into_response()
        }
        Err(e) => {
            let (st, code, msg) = map_err(&e);
            (
                st,
                Json(json!({ "success": false, "code": code, "error": msg })),
            )
                .into_response()
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FcSearchReq {
    query: String,
    #[serde(default = "default_search_limit")]
    limit: usize,
    lang: Option<String>,
    tbs: Option<String>,
    scrape_options: Option<ScrapeOptions>,
}

fn default_search_limit() -> usize {
    5
}

async fn search(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<FcSearchReq>,
) -> Response {
    if let Some(r) = auth_guard(&state, &headers) {
        return r;
    }
    let Some(base) = state.rustxng_url.as_deref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "success": false, "error": "set RUSTXNG_URL to enable /v1/search" })),
        )
            .into_response();
    };
    state.counters.search_total.fetch_add(1, Ordering::Relaxed);
    let time_range = req.tbs.as_deref().map(|t| match t {
        "qdr:d" => "day".to_string(),
        "qdr:w" => "week".to_string(),
        "qdr:m" => "month".to_string(),
        "qdr:y" => "year".to_string(),
        other => other.to_string(),
    });
    let q = SearchQuery {
        query: req.query,
        limit: req.limit,
        lang: req.lang,
        time_range,
        ..Default::default()
    };
    let res = match query_rustxng_rich(&state.search_client, base, &q).await {
        Ok(r) => r,
        Err(e) => {
            let (st, code, msg) = map_err(&e);
            return (
                st,
                Json(json!({ "success": false, "code": code, "error": msg })),
            )
                .into_response();
        }
    };
    let mut data: Vec<Value> = res
        .hits
        .into_iter()
        .map(|h| {
            let mut o = json!({
                "url": h.url,
                "title": h.title,
                "description": h.snippet.unwrap_or_default(),
            });
            if let Some(s) = h.score {
                o["score"] = json!(s);
            }
            if let Some(p) = h.published_date {
                o["publishedDate"] = json!(p);
            }
            o
        })
        .collect();
    if let Some(opts) = req.scrape_options {
        let formats = opts.format_names();
        let mode = mode_for_formats(&formats);
        let warnings = unsupported_warnings(&opts);
        let sem = Arc::new(tokio::sync::Semaphore::new(6));
        let mut futs = FuturesUnordered::new();
        for (idx, item) in data.iter().enumerate() {
            let Some(url) = item.get("url").and_then(Value::as_str).map(str::to_string) else {
                continue;
            };
            let s = state.clone();
            let sem_c = sem.clone();
            let fmts = formats.clone();
            let only_main = opts.only_main_content;
            let timeout_ms = opts.timeout;
            futs.push(async move {
                let Ok(_p) = sem_c.acquire_owned().await else {
                    return (idx, None);
                };
                let fr = FetchReq {
                    url,
                    mode,
                    only_main,
                    chunks: false,
                    max_bytes: Some(256 * 1024),
                    timeout_ms,
                    ignore_robots: None,
                    headers: HashMap::new(),
                    include_tags: Vec::new(),
                    exclude_tags: Vec::new(),
                    if_none_match: None,
                    if_modified_since: None,
                };
                (
                    idx,
                    fetch_doc(&s, &fr).await.ok().map(|(d, _, _)| (d, fmts)),
                )
            });
        }
        while let Some((idx, fetched)) = futs.next().await {
            if let Some((doc, fmts)) = fetched {
                let fc = doc_to_firecrawl(&doc, &fmts, &warnings);
                if let (Some(dst), Some(src)) = (data[idx].as_object_mut(), fc.as_object()) {
                    for (k, v) in src {
                        dst.insert(k.clone(), v.clone());
                    }
                }
            }
        }
    }
    Json(json!({ "success": true, "data": data })).into_response()
}

#[derive(Debug, Deserialize)]
struct ExtractReq {
    #[serde(default)]
    urls: Vec<String>,
    prompt: Option<String>,
    schema: Option<Value>,
}

/// Deterministic structured extraction backed by JSON-LD + HTML metadata.
/// Returns 501 if a free-form LLM prompt is supplied (no model is called).
async fn extract(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ExtractReq>,
) -> Response {
    if let Some(r) = auth_guard(&state, &headers) {
        return r;
    }
    if req.prompt.is_some() && state.llm.is_none() {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({
                "success": false,
                "code": "unsupported",
                "error": "set RUSTCRAWL_LLM_URL to enable LLM prompt extraction, or omit prompt for deterministic JSON-LD and metadata extraction."
            })),
        )
            .into_response();
    }
    if req.urls.is_empty() || req.urls.len() > 16 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "success": false, "error": "urls must contain 1..=16 items" })),
        )
            .into_response();
    }
    let mut extracted = Vec::new();
    for url in &req.urls {
        let fr = FetchReq {
            url: url.clone(),
            mode: ExtractMode::Markdown,
            only_main: true,
            chunks: false,
            max_bytes: None,
            timeout_ms: None,
            ignore_robots: None,
            headers: HashMap::new(),
            include_tags: Vec::new(),
            exclude_tags: Vec::new(),
            if_none_match: None,
            if_modified_since: None,
        };
        if let Ok((doc, _, _)) = fetch_doc(&state, &fr).await {
            if let Some(llm_cfg) = state.llm.as_deref()
                && (req.prompt.is_some() || req.schema.is_some())
            {
                match rc_engine::extract_with_llm(
                    &state.search_client,
                    llm_cfg,
                    &doc.content,
                    req.prompt.as_deref(),
                    req.schema.as_ref(),
                )
                .await
                {
                    Ok(val) => {
                        extracted.push(json!({ "url": doc.url, "data": val, "meta": doc.meta }));
                        continue;
                    }
                    Err(e) => {
                        extracted.push(json!({ "url": doc.url, "error": e.to_string(), "jsonLd": doc.json_ld, "meta": doc.meta }));
                        continue;
                    }
                }
            }
            let mut obj = json!({
                "url": doc.url,
                "meta": doc.meta,
                "jsonLd": doc.json_ld,
            });
            if let Some(props) = req
                .schema
                .as_ref()
                .and_then(|s| s.get("properties"))
                .and_then(Value::as_object)
            {
                let mut matched = serde_json::Map::new();
                for key in props.keys() {
                    if let Some(v) = doc.json_ld.iter().find_map(|ld| ld.get(key)).cloned() {
                        matched.insert(key.clone(), v);
                    }
                }
                obj["matched"] = Value::Object(matched);
            }
            extracted.push(obj);
        }
    }
    Json(json!({ "success": true, "data": extracted })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_formats_are_accepted_and_unsupported_ones_warn() {
        let req: ScrapeReq = serde_json::from_value(json!({
            "url": "https://example.com",
            "formats": [
                { "type": "markdown" },
                "links",
                { "type": "json", "schema": {} },
                "summary",
                { "type": "screenshot", "fullPage": true },
            ],
        }))
        .unwrap();
        let names = req.opts.format_names();
        assert_eq!(
            names,
            ["markdown", "links", "json", "summary", "screenshot"]
        );
        let warnings = unsupported_warnings(&req.opts);
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        assert!(warnings[0].contains("\"json\""));
        assert!(warnings[1].contains("\"summary\""));
        assert!(warnings[2].contains("screenshot"));
        let data = doc_to_firecrawl(&Document::default(), &names, &warnings);
        assert!(data.get("markdown").is_some() && data.get("links").is_some());
        assert!(data["warning"].as_str().unwrap().contains("json"));
    }
}
