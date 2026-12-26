//! Original RustCrawl streaming HTTP / NDJSON / SSE API.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures::stream::{self, FuturesUnordered, StreamExt};
use rc_engine::crawl::{CrawlOpts, PageResult, run_crawl, validate_crawl_opts};
use rc_engine::doc::{
    Document, ExtractMode, ParseOpts, parse_html_document, render_text_document_with_chunks,
};
use rc_engine::runs::{RunFinishGuard, RunKind, RunState, WebhookTarget, fire_webhook};
use rc_engine::search::{SearchQuery, query_rustxng_rich};
use rc_engine::sitemap::{DiscoverOpts, discover_site};
use rc_engine::{
    DiffEntry, Error, ErrorCode, FetchClient, FetchHeaders, Payload, WatchStore, watch_scope,
};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::mpsc;
use tokio_stream::wrappers::{BroadcastStream, ReceiverStream};

use crate::firecrawl;
use crate::mcp;
use crate::state::AppState;

const MAX_BODY: usize = 1024 * 1024;
const MAX_BATCH: usize = 256;
const DEFAULT_MAX_BYTES: usize = 1024 * 1024;
const HARD_MAX_BYTES: usize = 4 * 1024 * 1024;
// Set only by `stamp_peer_ip`, which discards any client-supplied value.
const PEER_IP_HEADER: &str = "x-rustcrawl-peer-ip";

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/metrics", get(metrics))
        .route("/fetch", post(fetch_post).get(fetch_get))
        .route("/batch", post(batch_post))
        .route("/crawl", post(crawl_post))
        .route("/discover", post(discover_post).get(discover_get))
        .route("/watch", post(watch_post))
        .route("/watches", get(watches_get))
        .route("/search", post(search_post))
        .route("/runs", get(runs_list))
        .route("/runs/{id}", get(run_get).delete(run_cancel))
        .route("/runs/{id}/stream", get(run_stream))
        .route(
            "/mcp",
            post(mcp::http_post)
                .get(mcp::http_method_not_allowed)
                .delete(mcp::http_method_not_allowed)
                .layer(DefaultBodyLimit::max(mcp::MAX_MCP_LINE_BYTES)),
        )
        .merge(firecrawl::router())
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .layer(middleware::from_fn(stamp_peer_ip))
        .with_state(state)
}

async fn stamp_peer_ip(mut req: Request, next: Next) -> Response {
    req.headers_mut().remove(PEER_IP_HEADER);
    if let Some(&ConnectInfo(peer)) = req.extensions().get::<ConnectInfo<SocketAddr>>()
        && let Ok(value) = HeaderValue::from_str(&peer.ip().to_string())
    {
        req.headers_mut().insert(PEER_IP_HEADER, value);
    }
    next.run(req).await
}

fn auth_failure_bucket(state: &AppState, headers: &HeaderMap) -> String {
    // The last hop is the one our proxy appended; earlier entries are client-controlled.
    let forwarded = state
        .trust_proxy_headers
        .then(|| headers.get_all("x-forwarded-for").iter().next_back())
        .flatten()
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.rsplit(',').next());
    let ip = forwarded
        .and_then(|s| s.trim().parse::<IpAddr>().ok())
        .or_else(|| headers.get(PEER_IP_HEADER)?.to_str().ok()?.parse().ok());
    match ip.map(|ip| ip.to_canonical()) {
        // One IPv6 client usually controls a whole /64.
        Some(IpAddr::V6(v6)) => {
            format!("ip:{}/64", Ipv6Addr::from_bits(v6.to_bits() & (!0 << 64)))
        }
        Some(ip) => format!("ip:{ip}"),
        None => "ip:local".into(),
    }
}

fn rate_limited(wait: u64) -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::RETRY_AFTER, wait.to_string())],
        Json(json!({ "code": "rate_limited", "message": "rate limit exceeded", "retry_after": wait })),
    )
        .into_response()
}

fn host_is_allowed_no_auth(state: &AppState, headers: &HeaderMap) -> bool {
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let bare = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host.split(':').next().unwrap_or("")
    }
    .to_ascii_lowercase();
    if matches!(bare.as_str(), "127.0.0.1" | "::1" | "localhost") {
        return true;
    }
    state
        .bind_host
        .as_deref()
        .is_some_and(|bh| bh.eq_ignore_ascii_case(&bare))
}

pub(crate) fn auth_guard(state: &AppState, headers: &HeaderMap) -> Option<Response> {
    let bucket = if !state.auth.is_enabled() {
        // Without a bearer token, enforce loopback/bind Host header to block DNS rebinding.
        if state.bind_host.is_some() && !host_is_allowed_no_auth(state, headers) {
            return Some(err_resp(
                StatusCode::FORBIDDEN,
                "forbidden_host",
                "Host header rejected (set RUSTCRAWL_TOKEN or RUSTCRAWL_KEYS for remote access)",
            ));
        }
        if !state.limiter.is_enabled() {
            return None;
        }
        if state.trust_proxy_headers {
            auth_failure_bucket(state, headers)
        } else {
            "ip:local".into()
        }
    } else {
        let supplied = headers.get(header::AUTHORIZATION);
        let got = supplied.and_then(|v| v.to_str().ok()).and_then(|v| {
            let (scheme, tok) = v.split_once(' ')?;
            scheme.eq_ignore_ascii_case("bearer").then_some(tok.trim())
        });
        let id = got.and_then(|s| state.auth.verify(s));
        // A request without credentials is not a guess and does not count.
        let succeeded = id.is_some() || supplied.is_none();
        if state.limiter.is_enabled() {
            let bucket = auth_failure_bucket(state, headers);
            if let Err(wait) = state.limiter.check_auth(&bucket, succeeded) {
                return Some(rate_limited(wait));
            }
        }
        match id {
            Some(id) => id,
            None => {
                return Some(err_resp(
                    StatusCode::UNAUTHORIZED,
                    "unauthorized",
                    "invalid bearer token",
                ));
            }
        }
    };
    state.limiter.check(&bucket).err().map(rate_limited)
}

/// Records a snapshot off the async workers and hands `doc` back.
pub(crate) async fn record_watch(
    watches: &WatchStore,
    doc: Document,
    only_main: bool,
) -> (Document, DiffEntry) {
    record_watch_scoped(watches, doc, only_main, String::new()).await
}

/// Like [`record_watch`], keyed by a non-default extraction scope.
pub(crate) async fn record_watch_scoped(
    watches: &WatchStore,
    doc: Document,
    only_main: bool,
    scope: String,
) -> (Document, DiffEntry) {
    let watches = watches.clone();
    // Diffing and persisting the snapshot would stall a runtime worker.
    tokio::task::spawn_blocking(move || {
        let diff = watches.record_scoped(
            &doc.url,
            only_main,
            &scope,
            &doc.xxh64,
            &doc.sha256,
            &doc.content,
            doc.meta.etag.clone(),
            doc.meta.last_modified.clone(),
        );
        (doc, diff)
    })
    .await
    .expect("watch record task failed")
}

fn ndjson_line<T: serde::Serialize>(value: &T) -> Option<String> {
    let mut line = serde_json::to_string(value).ok()?;
    line.push('\n');
    Some(line)
}

pub(crate) fn err_resp(status: StatusCode, code: &str, msg: &str) -> Response {
    (status, Json(json!({ "code": code, "message": msg }))).into_response()
}

pub(crate) fn map_err(e: &Error) -> (StatusCode, &'static str, String) {
    let status = match e.code() {
        ErrorCode::InvalidInput | ErrorCode::BlockedAddress => StatusCode::BAD_REQUEST,
        ErrorCode::Timeout => StatusCode::GATEWAY_TIMEOUT,
        ErrorCode::UnsupportedMedia => StatusCode::UNSUPPORTED_MEDIA_TYPE,
        _ => StatusCode::BAD_GATEWAY,
    };
    (status, e.code().as_str(), e.to_string())
}

pub(crate) fn engine_name() -> &'static str {
    if rc_native::native_active() {
        if cfg!(target_arch = "x86_64") {
            "zero-dom-c11-avx2"
        } else {
            "zero-dom-c11-portable"
        }
    } else {
        "zero-dom-rust-fallback"
    }
}

async fn health(State(state): State<AppState>) -> impl IntoResponse {
    let c = rc_native::caps();
    Json(json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "engine": engine_name(),
        "native_active": rc_native::native_active(),
        "caps": {
            "compiled_native": c.compiled_native,
            "avx2_fma": c.avx2_fma,
            "popcnt": c.popcnt,
            "bmi1": c.bmi1,
            "bmi2": c.bmi2,
        },
        "active_runs": state.runs.active(),
        "watches": state.watches.count(),
        "search_enabled": state.rustxng_url.is_some(),
        "llm_extract_enabled": state.llm.is_some(),
        "renderer_enabled": state.renderer_cmd.is_some(),
    }))
}

async fn metrics(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(r) = auth_guard(&state, &headers) {
        return r;
    }
    (
        [(header::CONTENT_TYPE, "text/plain; version=0.0.4")],
        state
            .counters
            .prometheus(state.runs.active(), state.watches.count()),
    )
        .into_response()
}

#[derive(Debug, Clone, Deserialize)]
pub struct FetchReq {
    pub url: String,
    #[serde(default)]
    pub mode: ExtractMode,
    #[serde(default = "yes")]
    pub only_main: bool,
    #[serde(default)]
    pub chunks: bool,
    #[serde(default)]
    pub max_bytes: Option<usize>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub ignore_robots: Option<bool>,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub include_tags: Vec<String>,
    #[serde(default)]
    pub exclude_tags: Vec<String>,
    #[serde(default)]
    pub if_none_match: Option<String>,
    #[serde(default)]
    pub if_modified_since: Option<String>,
    #[serde(default)]
    pub watch_id: Option<String>,
}

fn yes() -> bool {
    true
}

#[allow(clippy::too_many_arguments)]
fn parse_filtered_html(
    url: &str,
    html: String,
    include_tags: &[String],
    exclude_tags: &[String],
    mode: ExtractMode,
    only_main: bool,
    max_bytes: usize,
    chunks: bool,
    x_robots: Option<&str>,
    link: Option<&str>,
) -> Result<Document, Error> {
    let filtered = if include_tags.is_empty() && exclude_tags.is_empty() {
        html
    } else {
        rc_engine::filter_html_tags(&html, include_tags, exclude_tags)
    };
    parse_html_document(
        url,
        &filtered,
        ParseOpts {
            mode,
            only_main,
            max_bytes,
            include_chunks: chunks,
            x_robots_tag: x_robots,
            link_header: link,
        },
    )
}

pub(crate) async fn fetch_doc(
    state: &AppState,
    req: &FetchReq,
) -> Result<(Document, u64, bool), Error> {
    let _permit = state
        .fetch_sem
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| Error::Network("server shutting down".into()))?;
    let hdrs = FetchHeaders {
        custom: req.headers.clone(),
        if_none_match: req.if_none_match.clone(),
        if_modified_since: req.if_modified_since.clone(),
    };
    let timeout = req
        .timeout_ms
        .map(|ms| Duration::from_millis(ms.clamp(500, 60_000)));
    let respect = req.ignore_robots.map(|ig| !ig);
    let max_bytes = req
        .max_bytes
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_MAX_BYTES)
        .min(HARD_MAX_BYTES);

    let resp = state.client.get(&req.url, &hdrs, respect, timeout).await?;
    let elapsed_ms = resp.elapsed_ms;
    match resp.payload {
        Payload::NotModified => Ok((
            Document {
                url: resp.url,
                meta: rc_engine::Meta {
                    status: Some(304),
                    etag: resp.etag,
                    last_modified: resp.last_modified,
                    ..Default::default()
                },
                ..Default::default()
            },
            elapsed_ms,
            true,
        )),
        Payload::Html {
            body,
            content_type,
            x_robots,
            link,
        } => {
            state
                .counters
                .bytes_in
                .fetch_add(body.len() as u64, Ordering::Relaxed);
            let url = resp.url.clone();
            let mode = req.mode;
            let only_main = req.only_main;
            let chunks = req.chunks;
            let inc_tags = req.include_tags.clone();
            let exc_tags = req.exclude_tags.clone();
            let x_robots_spa = x_robots.clone();
            let link_spa = link.clone();
            let mut doc = tokio::task::spawn_blocking(move || {
                parse_filtered_html(
                    &url,
                    body,
                    &inc_tags,
                    &exc_tags,
                    mode,
                    only_main,
                    max_bytes,
                    chunks,
                    x_robots.as_deref(),
                    link.as_deref(),
                )
            })
            .await
            .map_err(|_| Error::ParseLimit("parser task panicked".into()))??;
            if doc.spa_hint
                && let Some(cmd) = state.renderer_cmd.as_deref()
                && let Ok(rendered_html) =
                    rc_engine::render_spa_html_with_config(cmd, &resp.url, state.client.config())
                        .await
            {
                let url2 = resp.url.clone();
                let inc_tags2 = req.include_tags.clone();
                let exc_tags2 = req.exclude_tags.clone();
                if let Ok(Ok(rendered_doc)) = tokio::task::spawn_blocking(move || {
                    parse_filtered_html(
                        &url2,
                        rendered_html,
                        &inc_tags2,
                        &exc_tags2,
                        mode,
                        only_main,
                        max_bytes,
                        chunks,
                        x_robots_spa.as_deref(),
                        link_spa.as_deref(),
                    )
                })
                .await
                {
                    doc = rendered_doc;
                }
            }
            doc.meta.status = Some(resp.status);
            doc.meta.content_type = Some(content_type);
            doc.meta.etag = resp.etag;
            doc.meta.last_modified = resp.last_modified;
            Ok((doc, elapsed_ms, false))
        }
        Payload::Text { body, content_type } => {
            state
                .counters
                .bytes_in
                .fetch_add(body.len() as u64, Ordering::Relaxed);
            let url = resp.url.clone();
            let chunks = req.chunks;
            let mut doc = tokio::task::spawn_blocking(move || {
                render_text_document_with_chunks(&url, &content_type, &body, max_bytes, chunks)
            })
            .await
            .map_err(|_| Error::ParseLimit("text renderer task panicked".into()))?;
            doc.meta.status = Some(resp.status);
            doc.meta.etag = resp.etag;
            doc.meta.last_modified = resp.last_modified;
            Ok((doc, elapsed_ms, false))
        }
        Payload::Binary {
            content_type,
            bytes,
        } => {
            if rc_engine::is_pdf(&content_type, &bytes) {
                state
                    .counters
                    .bytes_in
                    .fetch_add(bytes.len() as u64, Ordering::Relaxed);
                let mut doc =
                    rc_engine::extract_pdf_document(&resp.url, &bytes, max_bytes, req.chunks)
                        .await?;
                doc.meta.status = Some(resp.status);
                doc.meta.etag = resp.etag;
                doc.meta.last_modified = resp.last_modified;
                Ok((doc, elapsed_ms, false))
            } else {
                Err(Error::UnsupportedMedia(format!(
                    "unsupported binary content type {content_type} ({} bytes)",
                    bytes.len()
                )))
            }
        }
    }
}

async fn fetch_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<FetchReq>,
) -> Response {
    if let Some(r) = auth_guard(&state, &headers) {
        return r;
    }
    state.counters.fetch_total.fetch_add(1, Ordering::Relaxed);
    match fetch_doc(&state, &req).await {
        Ok((doc, elapsed_ms, not_modified)) => {
            if not_modified {
                (StatusCode::NOT_MODIFIED, Json(doc)).into_response()
            } else {
                Json(json!({ "elapsed_ms": elapsed_ms, "doc": doc })).into_response()
            }
        }
        Err(e) => {
            state.counters.fetch_errors.fetch_add(1, Ordering::Relaxed);
            let (st, code, msg) = map_err(&e);
            err_resp(st, code, &msg)
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct FetchQuery {
    pub url: String,
    pub mode: Option<ExtractMode>,
    pub only_main: Option<bool>,
    pub chunks: Option<bool>,
}

async fn fetch_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FetchQuery>,
) -> Response {
    let req = FetchReq {
        url: q.url,
        mode: q.mode.unwrap_or_default(),
        only_main: q.only_main.unwrap_or(true),
        chunks: q.chunks.unwrap_or(false),
        max_bytes: None,
        timeout_ms: None,
        ignore_robots: None,
        headers: HashMap::new(),
        include_tags: Vec::new(),
        exclude_tags: Vec::new(),
        if_none_match: None,
        if_modified_since: None,
        watch_id: None,
    };
    fetch_post(State(state), headers, Json(req)).await
}

#[derive(Debug, Deserialize)]
pub struct BatchReq {
    pub urls: Vec<String>,
    #[serde(default)]
    pub mode: ExtractMode,
    #[serde(default = "yes")]
    pub only_main: bool,
    #[serde(default)]
    pub chunks: bool,
    #[serde(default = "default_conc")]
    pub concurrency: usize,
    #[serde(default)]
    pub stream: bool,
    #[serde(default)]
    pub ignore_robots: Option<bool>,
    #[serde(default)]
    pub webhook: Option<WebhookTarget>,
}

fn default_conc() -> usize {
    8
}

fn wants_ndjson(headers: &HeaderMap, flag: bool) -> bool {
    flag || headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|a| a.contains("application/x-ndjson"))
}

async fn batch_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<BatchReq>,
) -> Response {
    if let Some(r) = auth_guard(&state, &headers) {
        return r;
    }
    if req.urls.is_empty() || req.urls.len() > MAX_BATCH {
        return err_resp(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            &format!("urls must contain 1..={MAX_BATCH} items"),
        );
    }
    state.counters.batch_total.fetch_add(1, Ordering::Relaxed);
    let conc = req.concurrency.clamp(1, 32);

    if wants_ndjson(&headers, req.stream) {
        let (tx, rx) = mpsc::channel::<String>(64);
        let st = state.clone();
        tokio::spawn(async move {
            let sem = Arc::new(tokio::sync::Semaphore::new(conc));
            let mut futs = FuturesUnordered::new();
            for url in req.urls {
                let s = st.clone();
                let sem_c = sem.clone();
                let mode = req.mode;
                let only_main = req.only_main;
                let chunks = req.chunks;
                let ignore = req.ignore_robots;
                futs.push(async move {
                    let Ok(_p) = sem_c.acquire_owned().await else {
                        return None;
                    };
                    let fr = FetchReq {
                        url: url.clone(),
                        mode,
                        only_main,
                        chunks,
                        max_bytes: None,
                        timeout_ms: None,
                        ignore_robots: ignore,
                        headers: HashMap::new(),
                        include_tags: Vec::new(),
                        exclude_tags: Vec::new(),
                        if_none_match: None,
                        if_modified_since: None,
                        watch_id: None,
                    };
                    let line = match fetch_doc(&s, &fr).await {
                        Ok((doc, elapsed_ms, _)) => {
                            json!({ "ok": true, "elapsed_ms": elapsed_ms, "doc": doc })
                        }
                        Err(e) => {
                            let (_, code, msg) = map_err(&e);
                            json!({ "ok": false, "url": url, "code": code, "message": msg })
                        }
                    };
                    ndjson_line(&line)
                });
            }
            while let Some(opt) = futs.next().await {
                if let Some(line) = opt
                    && tx.send(line).await.is_err()
                {
                    break;
                }
            }
        });
        let body = Body::from_stream(ReceiverStream::new(rx).map(Ok::<_, Infallible>));
        return Response::builder()
            .header(header::CONTENT_TYPE, "application/x-ndjson")
            .body(body)
            .unwrap();
    }

    let total = req.urls.len();
    let Some((id, cancel)) = state.runs.try_create(RunKind::Batch, total) else {
        return err_resp(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "run capacity exhausted",
        );
    };
    let run_id = id.clone();
    let st = state.clone();
    let guard = RunFinishGuard::new(state.runs.clone(), id.clone());
    tokio::spawn(async move {
        let sem = Arc::new(tokio::sync::Semaphore::new(conc));
        let mut futs = FuturesUnordered::new();
        for url in req.urls {
            let s = st.clone();
            let sem_c = sem.clone();
            let c = cancel.clone();
            let mode = req.mode;
            let only_main = req.only_main;
            let chunks = req.chunks;
            let ignore = req.ignore_robots;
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
                    chunks,
                    max_bytes: None,
                    timeout_ms: None,
                    ignore_robots: ignore,
                    headers: HashMap::new(),
                    include_tags: Vec::new(),
                    exclude_tags: Vec::new(),
                    if_none_match: None,
                    if_modified_since: None,
                    watch_id: None,
                };
                Some((url, fetch_doc(&s, &fr).await))
            });
        }
        while let Some(res) = futs.next().await {
            let Some((url, out)) = res else {
                break;
            };
            match out {
                Ok((doc, elapsed_ms, _)) => {
                    st.runs
                        .push_item(&run_id, json!({ "elapsed_ms": elapsed_ms, "doc": doc }));
                }
                Err(e) => {
                    let (_, code, msg) = map_err(&e);
                    st.runs
                        .push_error(&run_id, json!({ "url": url, "code": code, "message": msg }));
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
                "batch.cancelled"
            } else {
                "batch.done"
            };
            fire_webhook(st.client.http(), &wh, ev, &json!(snap)).await;
        }
    });

    Json(json!({ "run_id": id, "stream_url": format!("/runs/{id}/stream") })).into_response()
}

#[derive(Debug, Deserialize)]
pub struct CrawlReq {
    pub url: String,
    #[serde(default = "default_pages")]
    pub pages: usize,
    #[serde(default = "default_depth")]
    pub depth: usize,
    #[serde(default = "default_conc")]
    pub concurrency: usize,
    #[serde(default)]
    pub mode: ExtractMode,
    #[serde(default = "yes")]
    pub only_main: bool,
    #[serde(default)]
    pub chunks: bool,
    #[serde(default)]
    pub include: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub allow_subdomains: bool,
    #[serde(default)]
    pub allow_external: bool,
    #[serde(default)]
    pub follow_seed_redirect: bool,
    #[serde(default = "yes")]
    pub use_sitemaps: bool,
    #[serde(default = "yes")]
    pub dedupe_simhash: bool,
    #[serde(default)]
    pub ignore_robots: Option<bool>,
    #[serde(default)]
    pub stream: bool,
    #[serde(default)]
    pub webhook: Option<WebhookTarget>,
}

fn default_pages() -> usize {
    25
}
fn default_depth() -> usize {
    2
}

pub(crate) fn validate_crawl(
    client: &FetchClient,
    seed: &str,
    opts: &CrawlOpts,
) -> Result<(), Error> {
    client.check_url(seed)?;
    validate_crawl_opts(opts)
}

/// Forwards pages as NDJSON, cancelling the crawl once the client disconnects.
async fn forward_pages(
    mut rx: mpsc::Receiver<PageResult>,
    out: &mpsc::Sender<String>,
    cancel: &AtomicBool,
) {
    let forward = async {
        while let Some(item) = rx.recv().await {
            if let Some(line) = ndjson_line(&item)
                && out.send(line).await.is_err()
            {
                break;
            }
        }
    };
    tokio::select! {
        _ = forward => {}
        _ = out.closed() => {}
    }
    if out.is_closed() {
        cancel.store(true, Ordering::Relaxed);
    }
    // Returning drops `rx`, so a crawl blocked on a full channel can exit.
}

async fn crawl_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CrawlReq>,
) -> Response {
    if let Some(r) = auth_guard(&state, &headers) {
        return r;
    }
    state.counters.crawl_total.fetch_add(1, Ordering::Relaxed);
    let opts = CrawlOpts {
        pages: req.pages,
        depth: req.depth,
        concurrency: req.concurrency,
        mode: req.mode,
        only_main: req.only_main,
        chunks: req.chunks,
        include: req.include,
        exclude: req.exclude,
        allow_subdomains: req.allow_subdomains,
        allow_external: req.allow_external,
        follow_seed_redirect: req.follow_seed_redirect,
        use_sitemaps: req.use_sitemaps,
        dedupe_simhash: req.dedupe_simhash,
        respect_robots: req.ignore_robots.map(|ig| !ig),
        ..Default::default()
    };
    if let Err(e) = validate_crawl(&state.client, &req.url, &opts) {
        let (st, code, msg) = map_err(&e);
        return err_resp(st, code, &msg);
    }

    if wants_ndjson(&headers, req.stream) {
        let (tx, rx) = mpsc::channel::<PageResult>(64);
        let (out_tx, out_rx) = mpsc::channel::<String>(64);
        let client = state.client.clone();
        let seed = req.url;
        let cancel = Arc::new(AtomicBool::new(false));
        tokio::spawn(async move {
            let flag = cancel.clone();
            let err_seed = seed.clone();
            let handle =
                tokio::spawn(async move { run_crawl(&client, &seed, &opts, flag, tx).await });
            forward_pages(rx, &out_tx, &cancel).await;
            let line = match handle.await {
                Ok(Ok(summary)) => json!({ "outcome": "summary", "summary": summary }),
                Ok(Err(e)) => {
                    let (_, code, msg) = map_err(&e);
                    json!({
                        "outcome": "error",
                        "url": err_seed,
                        "depth": 0,
                        "code": code,
                        "message": msg
                    })
                }
                Err(_) => json!({
                    "outcome": "error",
                    "url": err_seed,
                    "depth": 0,
                    "code": "network",
                    "message": "crawl task failed"
                }),
            };
            if let Some(line) = ndjson_line(&line) {
                let _ = out_tx.send(line).await;
            }
        });
        let body = Body::from_stream(ReceiverStream::new(out_rx).map(Ok::<_, Infallible>));
        return Response::builder()
            .header(header::CONTENT_TYPE, "application/x-ndjson")
            .body(body)
            .unwrap();
    }

    let Some((id, cancel)) = state.runs.try_create(RunKind::Crawl, opts.pages) else {
        return err_resp(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "run capacity exhausted",
        );
    };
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
                    PageResult::Ok {
                        depth,
                        elapsed_ms,
                        doc,
                    } => {
                        st_rx.runs.push_item(
                            &id_rx,
                            json!({ "depth": depth, "elapsed_ms": elapsed_ms, "doc": doc }),
                        );
                    }
                    PageResult::Error {
                        url,
                        depth,
                        code,
                        message,
                    } => {
                        st_rx.runs.push_error(
                            &id_rx,
                            json!({ "url": url, "depth": depth, "code": code, "message": message }),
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
                        "crawl.cancelled"
                    } else {
                        "crawl.done"
                    };
                    fire_webhook(st.client.http(), &wh, ev, &json!(summary)).await;
                }
            }
            Err(e) => {
                let (_, code, msg) = map_err(&e);
                st.runs.push_error(
                    &run_id,
                    json!({ "url": seed, "code": code, "message": msg }),
                );
                guard.finish(RunState::Failed, 0);
            }
        }
    });

    Json(json!({ "run_id": id, "stream_url": format!("/runs/{id}/stream") })).into_response()
}

#[derive(Debug, Deserialize)]
pub struct DiscoverReq {
    pub url: String,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub filter: Option<String>,
    #[serde(default)]
    pub include_subdomains: bool,
    #[serde(default)]
    pub skip_sitemaps: bool,
}

async fn discover_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<DiscoverReq>,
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
        filter: req.filter,
        include_subdomains: req.include_subdomains,
        skip_sitemaps: req.skip_sitemaps,
        skip_seed_links: false,
        respect_robots: None,
    };
    match discover_site(&state.client, &req.url, &opts).await {
        Ok(report) => Json(report).into_response(),
        Err(e) => {
            let (st, code, msg) = map_err(&e);
            err_resp(st, code, &msg)
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct DiscoverQuery {
    pub url: String,
    pub limit: Option<usize>,
    pub filter: Option<String>,
}

async fn discover_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<DiscoverQuery>,
) -> Response {
    let req = DiscoverReq {
        url: q.url,
        limit: q.limit,
        filter: q.filter,
        include_subdomains: false,
        skip_sitemaps: false,
    };
    discover_post(State(state), headers, Json(req)).await
}

async fn watch_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(mut req): Json<FetchReq>,
) -> Response {
    if let Some(r) = auth_guard(&state, &headers) {
        return r;
    }
    state.counters.watch_total.fetch_add(1, Ordering::Relaxed);
    let scope = watch_scope(
        req.mode,
        &req.headers,
        &req.include_tags,
        &req.exclude_tags,
        req.watch_id.as_deref(),
    );
    if req.if_none_match.is_none() && req.if_modified_since.is_none() {
        let (etag, lm) = state
            .watches
            .validators_scoped(&req.url, req.only_main, &scope);
        req.if_none_match = etag;
        req.if_modified_since = lm;
    }
    match fetch_doc(&state, &req).await {
        Ok((doc, elapsed_ms, true)) => Json(json!({
            "elapsed_ms": elapsed_ms,
            "not_modified": true,
            "diff": {
                "url": doc.url,
                "status": "unchanged",
                "recorded_at": chrono::Utc::now().to_rfc3339(),
                "hamming_distance": 0,
            },
            "doc": doc,
        }))
        .into_response(),
        Ok((doc, elapsed_ms, false)) => {
            let (doc, diff) = record_watch_scoped(&state.watches, doc, req.only_main, scope).await;
            Json(json!({ "elapsed_ms": elapsed_ms, "diff": diff, "doc": doc })).into_response()
        }
        Err(e) => {
            let (st, code, msg) = map_err(&e);
            err_resp(st, code, &msg)
        }
    }
}

async fn watches_get(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(r) = auth_guard(&state, &headers) {
        return r;
    }
    Json(json!({ "urls": state.watches.list() })).into_response()
}

async fn search_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(q): Json<SearchQuery>,
) -> Response {
    if let Some(r) = auth_guard(&state, &headers) {
        return r;
    }
    let Some(base) = state.rustxng_url.as_deref() else {
        return err_resp(
            StatusCode::SERVICE_UNAVAILABLE,
            "search_unconfigured",
            "set RUSTXNG_URL to enable /search",
        );
    };
    state.counters.search_total.fetch_add(1, Ordering::Relaxed);
    let search_res = match query_rustxng_rich(&state.search_client, base, &q).await {
        Ok(h) => h,
        Err(e) => {
            let (st, code, msg) = map_err(&e);
            return err_resp(st, code, &msg);
        }
    };
    let mut hits = search_res.hits;
    if wants_ndjson(&headers, q.stream) {
        let (tx, rx) = mpsc::channel::<String>(64);
        let st = state.clone();
        tokio::spawn(async move {
            if !q.fetch_content {
                for h in hits {
                    if let Some(line) = ndjson_line(&h)
                        && tx.send(line).await.is_err()
                    {
                        break;
                    }
                }
                return;
            }
            let conc = q.concurrency.unwrap_or(8).clamp(1, 32);
            let sem = Arc::new(tokio::sync::Semaphore::new(conc));
            let mut futs = FuturesUnordered::new();
            for mut hit in hits {
                let s = st.clone();
                let sem_c = sem.clone();
                let mode = q.mode;
                let only_main = q.only_main;
                let chunks = q.chunks;
                let max_bytes = q.max_bytes.unwrap_or(256 * 1024);
                futs.push(async move {
                    let Ok(_p) = sem_c.acquire_owned().await else {
                        return None;
                    };
                    let fr = FetchReq {
                        url: hit.url.clone(),
                        mode,
                        only_main,
                        chunks,
                        max_bytes: Some(max_bytes),
                        timeout_ms: None,
                        ignore_robots: None,
                        headers: HashMap::new(),
                        include_tags: Vec::new(),
                        exclude_tags: Vec::new(),
                        if_none_match: None,
                        if_modified_since: None,
                        watch_id: None,
                    };
                    match fetch_doc(&s, &fr).await {
                        Ok((d, _, _)) => {
                            hit.content = Some(d.content);
                            hit.raw = d.raw;
                            hit.meta = Some(d.meta);
                            hit.chunks = d.chunks;
                        }
                        Err(e) => hit.fetch_error = Some(e.to_string()),
                    }
                    ndjson_line(&hit)
                });
            }
            while let Some(opt) = futs.next().await {
                if let Some(line) = opt
                    && tx.send(line).await.is_err()
                {
                    break;
                }
            }
        });
        let body = Body::from_stream(ReceiverStream::new(rx).map(Ok::<_, Infallible>));
        return Response::builder()
            .header(header::CONTENT_TYPE, "application/x-ndjson")
            .body(body)
            .unwrap();
    }

    if q.fetch_content {
        let conc = q.concurrency.unwrap_or(8).clamp(1, 32);
        let sem = Arc::new(tokio::sync::Semaphore::new(conc));
        let mut futs = FuturesUnordered::new();
        for (idx, h) in hits.iter().enumerate() {
            let s = state.clone();
            let u = h.url.clone();
            let sem_c = sem.clone();
            let mode = q.mode;
            let only_main = q.only_main;
            let chunks = q.chunks;
            let max_bytes = q.max_bytes.unwrap_or(256 * 1024);
            futs.push(async move {
                let Ok(_p) = sem_c.acquire_owned().await else {
                    return (idx, Err("cancelled".to_string()));
                };
                let fr = FetchReq {
                    url: u,
                    mode,
                    only_main,
                    chunks,
                    max_bytes: Some(max_bytes),
                    timeout_ms: None,
                    ignore_robots: None,
                    headers: HashMap::new(),
                    include_tags: Vec::new(),
                    exclude_tags: Vec::new(),
                    if_none_match: None,
                    if_modified_since: None,
                    watch_id: None,
                };
                (
                    idx,
                    fetch_doc(&s, &fr)
                        .await
                        .map(|(d, _, _)| d)
                        .map_err(|e| e.to_string()),
                )
            });
        }
        while let Some((idx, res)) = futs.next().await {
            match res {
                Ok(d) => {
                    hits[idx].content = Some(d.content);
                    hits[idx].raw = d.raw;
                    hits[idx].meta = Some(d.meta);
                    hits[idx].chunks = d.chunks;
                }
                Err(e) => hits[idx].fetch_error = Some(e),
            }
        }
    }
    Json(json!({
        "hits": hits,
        "suggestions": search_res.suggestions,
        "corrections": search_res.corrections,
        "answers": search_res.answers,
        "infoboxes": search_res.infoboxes,
        "unresponsive_engines": search_res.unresponsive_engines,
        "timings": search_res.timings,
        "query_understanding": search_res.query_understanding,
        "number_of_results": search_res.number_of_results,
        "search_mode": search_res.search_mode,
        "fallback_used": search_res.fallback_used,
    }))
    .into_response()
}

async fn runs_list(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(r) = auth_guard(&state, &headers) {
        return r;
    }
    Json(json!({ "runs": state.runs.list() })).into_response()
}

#[derive(Debug, Deserialize)]
pub struct PageQuery {
    pub offset: Option<usize>,
    pub limit: Option<usize>,
}

async fn run_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<PageQuery>,
) -> Response {
    if let Some(r) = auth_guard(&state, &headers) {
        return r;
    }
    let offset = q.offset.unwrap_or(0);
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    match state.runs.get_page(&id, offset, limit) {
        Some(snap) => Json(snap).into_response(),
        None => err_resp(StatusCode::NOT_FOUND, "not_found", "run not found"),
    }
}

async fn run_cancel(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Some(r) = auth_guard(&state, &headers) {
        return r;
    }
    match state.runs.cancel_state(&id) {
        Some(RunState::Cancelled) => Json(json!({ "state": "cancelled" })).into_response(),
        Some(other) => (
            StatusCode::CONFLICT,
            Json(json!({
                "code": "already_finished",
                "state": other,
                "message": "run already finished",
            })),
        )
            .into_response(),
        None => err_resp(StatusCode::NOT_FOUND, "not_found", "run not found"),
    }
}

async fn run_stream(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Some(r) = auth_guard(&state, &headers) {
        return r;
    }
    let Some((rx, terminal)) = state.runs.subscribe(&id) else {
        return err_resp(StatusCode::NOT_FOUND, "not_found", "run not found");
    };
    if let Some(st) = terminal {
        let total = state.runs.run_total(&id).unwrap_or(0);
        let data = serde_json::to_string(&rc_engine::runs::RunEvent::Finished { state: st, total })
            .unwrap_or_default();
        return Sse::new(stream::once(async move {
            Ok::<_, Infallible>(Event::default().data(data))
        }))
        .into_response();
    }
    // End the stream right after emitting `Finished` instead of polling for another event.
    let s = stream::unfold(
        (BroadcastStream::new(rx), false),
        |(mut inner, done)| async move {
            if done {
                return None;
            }
            let msg = inner.next().await?;
            let (ev, finished) = match msg {
                Ok(ev) => {
                    let is_done = matches!(ev, rc_engine::runs::RunEvent::Finished { .. });
                    let data = serde_json::to_string(&ev).unwrap_or_default();
                    (Event::default().data(data), is_done)
                }
                Err(tokio_stream::wrappers::errors::BroadcastStreamRecvError::Lagged(n)) => {
                    (Event::default().event("lagged").data(n.to_string()), false)
                }
            };
            Some((Ok::<_, Infallible>(ev), (inner, finished)))
        },
    );
    Sse::new(
        stream::once(async { Ok::<_, Infallible>(Event::default().comment("connected")) }).chain(s),
    )
    .keep_alive(KeepAlive::default())
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ratelimit::{ApiAuth, RateLimiter};
    use http_body_util::BodyExt;
    use rc_engine::{FetchClient, FetchConfig, WatchStore};
    use tower::ServiceExt;

    fn state() -> AppState {
        let client = FetchClient::new(FetchConfig::default()).unwrap();
        AppState::new(client, WatchStore::default(), None, None)
            .with_auth(ApiAuth::from_keys(["good".into()]))
    }

    async fn status(app: &Router, token: Option<&str>, peer: &str, spoof: &str) -> StatusCode {
        let mut req = Request::get("/runs").header(PEER_IP_HEADER, spoof);
        if let Some(token) = token {
            req = req.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let mut req = req.body(Body::empty()).unwrap();
        let peer: SocketAddr = peer.parse().unwrap();
        req.extensions_mut().insert(ConnectInfo(peer));
        app.clone().oneshot(req).await.unwrap().status()
    }

    #[tokio::test]
    async fn repeated_bad_tokens_lock_out_the_peer_ip() {
        let app = router(state().with_limiter(RateLimiter::new(Some(3))));
        let (a, b) = ("192.0.2.1:1000", "192.0.2.2:1000");
        for _ in 0..5 {
            assert_eq!(status(&app, None, a, "x").await, StatusCode::UNAUTHORIZED);
        }
        for i in 0..3 {
            // A forged peer header must not select a fresh bucket.
            let got = status(&app, Some("bad"), a, &format!("198.51.100.{i}")).await;
            assert_eq!(got, StatusCode::UNAUTHORIZED);
        }
        for token in ["bad", "good"] {
            let got = status(&app, Some(token), a, "x").await;
            assert_eq!(got, StatusCode::TOO_MANY_REQUESTS);
        }
        assert_eq!(status(&app, Some("good"), b, "x").await, StatusCode::OK);
    }

    #[tokio::test]
    async fn finished_stream_reports_the_run_total() {
        let state = state();
        let (id, _) = state.runs.try_create(RunKind::Batch, 7).unwrap();
        state.runs.finish(&id, RunState::Done, 7);
        let req = Request::get(format!("/runs/{id}/stream"))
            .header(header::AUTHORIZATION, "Bearer good")
            .body(Body::empty())
            .unwrap();
        let resp = router(state).oneshot(req).await.unwrap();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&body).contains("\"total\":7"));
    }

    #[tokio::test]
    async fn client_disconnect_cancels_an_idle_crawl() {
        let (tx, rx) = mpsc::channel::<PageResult>(1);
        let (out, out_rx) = mpsc::channel::<String>(1);
        drop(out_rx);
        let cancel = AtomicBool::new(false);
        let idle = forward_pages(rx, &out, &cancel);
        tokio::time::timeout(Duration::from_secs(1), idle)
            .await
            .unwrap();
        assert!(cancel.load(Ordering::Relaxed));
        assert!(tx.is_closed());
    }

    #[tokio::test]
    async fn live_sse_closes_on_finish_and_cancel_finished_returns_conflict() {
        let state = state();
        let (id, _) = state.runs.try_create(RunKind::Batch, 1).unwrap();
        let app = router(state.clone());
        let req = Request::get(format!("/runs/{id}/stream"))
            .header(header::AUTHORIZATION, "Bearer good")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let runs = state.runs.clone();
        let finish_id = id.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            runs.finish(&finish_id, RunState::Done, 1);
        });
        let body = tokio::time::timeout(Duration::from_secs(2), resp.into_body().collect())
            .await
            .expect("live SSE did not close after finish")
            .unwrap()
            .to_bytes();
        assert!(String::from_utf8_lossy(&body).contains("\"finished\""));

        let del = Request::delete(format!("/runs/{id}"))
            .header(header::AUTHORIZATION, "Bearer good")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(del).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn crawl_validation_respects_allowed_cidrs_and_pattern_limit() {
        let client = FetchClient::new(FetchConfig {
            allowed_cidrs: vec!["127.0.0.1/32".parse().unwrap()],
            ..Default::default()
        })
        .unwrap();
        let opts = CrawlOpts::default();
        assert!(validate_crawl(&client, "http://127.0.0.1/a", &opts).is_ok());

        let strict_client = FetchClient::new(FetchConfig::default()).unwrap();
        assert!(validate_crawl(&strict_client, "http://127.0.0.1/a", &opts).is_err());

        let too_many = CrawlOpts {
            include: (0..17).map(|_| "/p".to_string()).collect(),
            ..Default::default()
        };
        assert!(validate_crawl(&client, "http://127.0.0.1/a", &too_many).is_err());
    }
}
