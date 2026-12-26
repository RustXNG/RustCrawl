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

use crate::api::{
    FetchReq, PageQuery, auth_guard, err_resp, fetch_doc, map_err, record_watch_scoped,
    validate_crawl,
};
use crate::state::AppState;

const MAX_BATCH: usize = 256;
const EXTRACT_CONCURRENCY: usize = 8;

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

#[derive(Debug, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct ScrapeOptions {
    formats: Vec<FormatSpec>,
    only_main_content: bool,
    headers: HashMap<String, String>,
    include_tags: Vec<String>,
    exclude_tags: Vec<String>,
    timeout: Option<u64>,
    wait_for: Option<u64>,
    actions: Vec<Value>,
    #[serde(flatten)]
    unknown: std::collections::BTreeMap<String, serde::de::IgnoredAny>,
}

impl Default for ScrapeOptions {
    fn default() -> Self {
        Self {
            formats: Vec::new(),
            only_main_content: true,
            headers: HashMap::new(),
            include_tags: Vec::new(),
            exclude_tags: Vec::new(),
            timeout: None,
            wait_for: None,
            actions: Vec::new(),
            unknown: Default::default(),
        }
    }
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

    fn fetch_request(&self, url: String, mode: ExtractMode, max_bytes: Option<usize>) -> FetchReq {
        FetchReq {
            url,
            mode,
            only_main: self.only_main_content,
            chunks: false,
            max_bytes,
            timeout_ms: self.timeout,
            ignore_robots: None,
            headers: self.headers.clone(),
            include_tags: self.include_tags.clone(),
            exclude_tags: self.exclude_tags.clone(),
            if_none_match: None,
            if_modified_since: None,
            watch_id: None,
        }
    }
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

fn doc_to_firecrawl(doc: Document, formats: &[String], warnings: &[String]) -> Value {
    let want_all = formats.is_empty();
    let want_md = want_all || formats.iter().any(|f| f == "markdown");
    let want_html = formats.iter().any(|f| f == "html" || f == "rawHtml");
    let want_links = formats.iter().any(|f| f == "links");

    let mut data = serde_json::Map::new();
    if want_md {
        data.insert("markdown".into(), Value::String(doc.content));
    }
    if want_html && let Some(raw) = doc.raw {
        if formats.iter().any(|f| f == "html") {
            if formats.iter().any(|f| f == "rawHtml") {
                data.insert("rawHtml".into(), Value::String(raw.clone()));
            }
            data.insert("html".into(), Value::String(raw));
        } else {
            data.insert("rawHtml".into(), Value::String(raw));
        }
    }
    if want_links {
        data.insert("links".into(), Value::from(doc.links));
    }
    if !doc.json_ld.is_empty() {
        data.insert("jsonLd".into(), Value::Array(doc.json_ld));
    }
    let mut meta = serde_json::Map::new();
    meta.insert("sourceURL".into(), Value::String(doc.url));
    if let Some(s) = doc.meta.status {
        meta.insert("statusCode".into(), json!(s));
    }
    for (key, value) in [
        ("title", doc.meta.title),
        ("description", doc.meta.description),
        ("language", doc.meta.lang),
        ("ogImage", doc.meta.image),
        ("contentType", doc.meta.content_type),
    ] {
        if let Some(value) = value {
            meta.insert(key.into(), Value::String(value));
        }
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
    if let Some(name) = opts.unknown.keys().next() {
        w.push(format!(
            "ignored {} unsupported scrape option(s), including {name:.32?}",
            opts.unknown.len()
        ));
    }
    w
}

fn success_data(data: Value) -> Response {
    // Assigned rather than passed to `json!`, which would deep-copy the payload.
    let mut body = json!({ "success": true });
    body["data"] = data;
    Json(body).into_response()
}

fn multi_warnings(opts: &ScrapeOptions) -> Vec<String> {
    let mut warnings = unsupported_warnings(opts);
    if opts.formats.iter().any(|f| f.name() == "changeTracking") {
        warnings.push("changeTracking is only supported on /v1/scrape and was ignored".into());
    }
    warnings
}

fn with_warnings(mut body: Value, warnings: &[String]) -> Response {
    if !warnings.is_empty() {
        body["warning"] = json!(warnings.join("; "));
    }
    Json(body).into_response()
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
    let mut fr = req
        .opts
        .fetch_request(req.url, mode_for_formats(&formats), None);
    let track = formats.iter().any(|f| f == "changeTracking");
    let watch_scope = if track {
        rc_engine::watch_scope(
            fr.mode,
            &fr.headers,
            &fr.include_tags,
            &fr.exclude_tags,
            None,
        )
    } else {
        String::new()
    };
    if track {
        let (etag, lm) = state
            .watches
            .validators_scoped(&fr.url, fr.only_main, &watch_scope);
        fr.if_none_match = etag;
        fr.if_modified_since = lm;
    }
    match fetch_doc(&state, &fr).await {
        Ok((doc, _, true)) => {
            let mut data = doc_to_firecrawl(doc, &formats, &warnings);
            if track {
                data["changeTracking"] = json!({
                    "changeStatus": "same",
                    "notModified": true,
                });
            }
            success_data(data)
        }
        Ok((doc, _, false)) => {
            let (doc, diff) = if track {
                let (doc, diff) = record_watch_scoped(
                    &state.watches,
                    doc,
                    req.opts.only_main_content,
                    watch_scope,
                )
                .await;
                (doc, Some(diff))
            } else {
                (doc, None)
            };
            let mut data = doc_to_firecrawl(doc, &formats, &warnings);
            if let Some(diff) = diff {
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
            success_data(data)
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
    let warnings = multi_warnings(&req.opts);
    let response = with_warnings(
        json!({
            "success": true,
            "id": id,
            "url": format!("/v1/batch/scrape/{id}"),
        }),
        &warnings,
    );
    let mode = mode_for_formats(&formats);
    let guard = RunFinishGuard::new(state.runs.clone(), id.clone());
    tokio::spawn(async move {
        let sem = Arc::new(tokio::sync::Semaphore::new(8));
        let mut futs = FuturesUnordered::new();
        for url in req.urls {
            let s = st.clone();
            let sem_c = sem.clone();
            let c = cancel.clone();
            let opts = &req.opts;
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
                let fr = opts.fetch_request(url.clone(), mode, None);
                Some((url, fetch_doc(&s, &fr).await))
            });
        }
        while let Some(res) = futs.next().await {
            let Some((url, out)) = res else { break };
            match out {
                Ok((doc, _, _)) => st
                    .runs
                    .push_item(&run_id, doc_to_firecrawl(doc, &formats, &warnings)),
                Err(e) => {
                    let (_, code, msg) = map_err(&e);
                    st.runs
                        .push_error(&run_id, json!({ "url": url, "code": code, "error": msg }));
                }
            }
        }
        let cancelled = cancel.load(Ordering::Relaxed);
        let final_state = guard.finish(
            if cancelled {
                RunState::Cancelled
            } else {
                RunState::Done
            },
            total,
        );
        if let Some(wh) = req.webhook
            && let Some(snap) = st.runs.get_page(&run_id, 0, 50)
        {
            let ev = if final_state == RunState::Cancelled {
                "batch_scrape.failed"
            } else {
                "batch_scrape.completed"
            };
            fire_webhook(st.client.http(), &wh, ev, &json!(snap)).await;
        }
    });
    response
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
    follow_seed_redirect: bool,
    #[serde(default)]
    ignore_sitemap: bool,
    #[serde(default)]
    scrape_options: ScrapeOptions,
    webhook: Option<WebhookTarget>,
    #[serde(flatten)]
    unknown: std::collections::BTreeMap<String, serde::de::IgnoredAny>,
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
    let mut warnings = multi_warnings(&req.scrape_options);
    if let Some(name) = req.unknown.keys().next() {
        warnings.push(format!(
            "ignored {} unsupported crawl option(s), including {name:.32?}",
            req.unknown.len()
        ));
    }
    let scrape = req.scrape_options;
    if !scrape.include_tags.is_empty()
        || !scrape.exclude_tags.is_empty()
        || !scrape.headers.is_empty()
        || scrape.timeout.is_some()
    {
        warnings.push("crawl ignores includeTags, excludeTags, headers and timeout".into());
    }
    let opts = CrawlOpts {
        pages: req.limit,
        depth: req.max_depth,
        mode: mode_for_formats(&formats),
        only_main: scrape.only_main_content,
        include: req.include_paths,
        exclude: req.exclude_paths,
        allow_subdomains: req.allow_subdomains,
        allow_external: req.allow_external_links,
        follow_seed_redirect: req.follow_seed_redirect,
        use_sitemaps: !req.ignore_sitemap,
        ..Default::default()
    };
    if let Err(e) = validate_crawl(&state.client, &req.url, &opts) {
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
    let response = with_warnings(
        json!({
            "success": true,
            "id": id,
            "url": format!("/v1/crawl/{id}"),
        }),
        &warnings,
    );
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
                            .push_item(&id_rx, doc_to_firecrawl(*doc, &formats, &warnings));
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
                let final_state = guard.finish_crawl(
                    if cancelled {
                        RunState::Cancelled
                    } else {
                        RunState::Done
                    },
                    summary.fetched,
                    summary.truncated,
                );
                if let Some(wh) = req.webhook {
                    let ev = if final_state == RunState::Cancelled {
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
    response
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
    match state.runs.cancel_state(&id) {
        Some(RunState::Cancelled) => Json(json!({ "status": "cancelled" })).into_response(),
        Some(other) => {
            let status = match other {
                RunState::Running => "scraping",
                RunState::Done => "completed",
                RunState::Failed => "failed",
                RunState::Cancelled => "cancelled",
            };
            (
                StatusCode::CONFLICT,
                Json(json!({
                    "success": false,
                    "status": status,
                    "error": "job already finished",
                })),
            )
                .into_response()
        }
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "success": false, "error": "job not found" })),
        )
            .into_response(),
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
        skip_seed_links: false,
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
    #[serde(alias = "search_mode", alias = "mode")]
    search_mode: Option<String>,
    strategy: Option<String>,
    #[serde(default)]
    explain: bool,
    #[serde(default, alias = "include_evidence")]
    include_evidence: bool,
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
        search_mode: req.search_mode,
        strategy: req.strategy,
        explain: req.explain,
        include_evidence: req.include_evidence,
        fetch_content: req.scrape_options.is_some(),
        ..Default::default()
    };
    let mut res = match query_rustxng_rich(&state.search_client, base, &q).await {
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
    let mut data: Vec<Value> = std::mem::take(&mut res.hits)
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
            if let Some(score) = h.relevance_score {
                o["relevance_score"] = json!(score);
            }
            if let Some(p) = h.published_date {
                o["publishedDate"] = json!(p);
            }
            o
        })
        .collect();
    let mut warnings = Vec::new();
    if let Some(opts) = req.scrape_options {
        let formats = opts.format_names();
        let mode = mode_for_formats(&formats);
        warnings = multi_warnings(&opts);
        let sem = Arc::new(tokio::sync::Semaphore::new(6));
        let mut futs = FuturesUnordered::new();
        for (idx, item) in data.iter().enumerate() {
            let Some(url) = item.get("url").and_then(Value::as_str).map(str::to_owned) else {
                continue;
            };
            let s = state.clone();
            let sem_c = sem.clone();
            let fr = opts.fetch_request(url, mode, Some(256 * 1024));
            futs.push(async move {
                let Ok(_permit) = sem_c.acquire_owned().await else {
                    return (idx, Err(rc_engine::Error::Network("cancelled".into())));
                };
                (idx, fetch_doc(&s, &fr).await.map(|(doc, _, _)| doc))
            });
        }
        while let Some((idx, fetched)) = futs.next().await {
            match fetched {
                Ok(doc) => {
                    let fc = doc_to_firecrawl(doc, &formats, &warnings);
                    if let (Some(dst), Value::Object(src)) = (data[idx].as_object_mut(), fc) {
                        dst.extend(src);
                    }
                }
                Err(e) => {
                    let (_, code, msg) = map_err(&e);
                    data[idx]["code"] = json!(code);
                    data[idx]["error"] = json!(msg);
                }
            }
        }
    }
    let mut body = json!(res);
    body.as_object_mut().unwrap().remove("hits");
    body["success"] = json!(true);
    body["data"] = Value::Array(data);
    with_warnings(body, &warnings)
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
    let sem = tokio::sync::Semaphore::new(req.urls.len().min(EXTRACT_CONCURRENCY));
    let mut futs = FuturesUnordered::new();
    for (idx, url) in req.urls.iter().enumerate() {
        let (state, req, sem) = (&state, &req, &sem);
        futs.push(async move {
            let _permit = sem.acquire().await.ok();
            (idx, extract_one(state, req, url).await)
        });
    }
    let mut slots: Vec<Option<Result<Value, Value>>> = vec![None; req.urls.len()];
    while let Some((idx, item)) = futs.next().await {
        slots[idx] = Some(item);
    }
    let mut extracted = Vec::new();
    let mut errors = Vec::new();
    for item in slots.into_iter().flatten() {
        match item {
            Ok(value) => extracted.push(value),
            Err(error) => errors.push(error),
        }
    }
    if extracted.is_empty() {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({
                "success": false, "error": "extraction failed for all URLs",
                "data": [], "errors": errors,
            })),
        )
            .into_response();
    }
    if errors.is_empty() {
        return success_data(Value::Array(extracted));
    }
    let mut body = json!({ "success": true, "partial": true });
    body["data"] = Value::Array(extracted);
    body["errors"] = Value::Array(errors);
    Json(body).into_response()
}

/// Extracts one URL, returning the error entry on fetch or LLM failure.
async fn extract_one(state: &AppState, req: &ExtractReq, url: &str) -> Result<Value, Value> {
    let fr = ScrapeOptions::default().fetch_request(url.to_string(), ExtractMode::Markdown, None);
    let doc = match fetch_doc(state, &fr).await {
        Ok((doc, _, _)) => doc,
        Err(e) => {
            let (_, code, error) = map_err(&e);
            return Err(json!({ "url": fr.url, "code": code, "error": error }));
        }
    };
    if let Some(llm_cfg) = state.llm.as_deref()
        && (req.prompt.is_some() || req.schema.is_some())
    {
        let outcome = rc_engine::extract_with_llm(
            &state.search_client,
            llm_cfg,
            &doc.content,
            req.prompt.as_deref(),
            req.schema.as_ref(),
        )
        .await;
        return match outcome {
            Ok(val) => Ok(json!({ "url": doc.url, "data": val, "meta": doc.meta })),
            Err(e) => {
                let (_, code, error) = map_err(&e);
                Err(
                    json!({ "url": fr.url, "code": code, "error": error, "jsonLd": doc.json_ld, "meta": doc.meta }),
                )
            }
        };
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
    Ok(obj)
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
        let data = doc_to_firecrawl(Document::default(), &names, &warnings);
        assert!(data.get("markdown").is_some() && data.get("links").is_some());
        assert!(data["warning"].as_str().unwrap().contains("json"));
    }

    #[test]
    fn crawl_req_accepts_unknown_firecrawl_sdk_fields_with_warning() {
        let req: CrawlReq = serde_json::from_value(json!({
            "url": "https://example.com",
            "origin": "api-sdk",
            "maxDiscoveryDepth": 3,
        }))
        .unwrap();
        assert!(req.scrape_options.only_main_content);
        assert!(req.unknown.contains_key("origin"));
        assert!(req.unknown.contains_key("maxDiscoveryDepth"));
    }
}
