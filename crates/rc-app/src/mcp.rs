//! Minimal zero-dependency MCP server (JSON-RPC 2.0 over stdio and Streamable HTTP).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures::stream::{FuturesUnordered, StreamExt};
use rc_engine::crawl::{CrawlOpts, PageResult, run_crawl};
use rc_engine::doc::{
    ExtractMode, ParseOpts, parse_html_document, render_text_document_with_chunks,
};
use rc_engine::pipeline::{AutoContext, run_auto_one};
use rc_engine::search::{SearchClient, SearchQuery, query_rustxng_rich, rustxng_client};
use rc_engine::sitemap::{DiscoverOpts, discover_site};
use rc_engine::{FetchClient, FetchHeaders, Payload, WatchStore};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Semaphore, mpsc};

use crate::api::{
    FetchReq, auth_guard, auto_opts_from_req, record_watch_scoped, report_to_doc,
    validate_remote_url,
};
use crate::state::{AppState, GLOBAL_FETCH_LIMIT, server_auto_opts};

const PROTOCOL_VERSION: &str = "2024-11-05";
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18"];
const MAX_HTTP_BATCH: usize = 64;
const HTTP_BATCH_CONCURRENCY: usize = 8;

pub const MAX_MCP_LINE_BYTES: usize = 4 * 1024 * 1024;

pub async fn http_post(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    if let Some(r) = auth_guard(&state, &headers) {
        return r;
    }
    if body.len() > MAX_MCP_LINE_BYTES {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32600, "message": "request exceeds 4 MiB limit" }
            })),
        )
            .into_response();
    }
    let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32700, "message": "parse error" }
            })),
        )
            .into_response();
    };
    match msg {
        Value::Array(items) => {
            if items.is_empty() || items.len() > MAX_HTTP_BATCH {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "jsonrpc": "2.0",
                        "id": Value::Null,
                        "error": { "code": -32600, "message": "invalid batch size" }
                    })),
                )
                    .into_response();
            }
            // Bounded because not every tool draws from the global fetch budget.
            let sem = Semaphore::new(HTTP_BATCH_CONCURRENCY);
            let mut futs = FuturesUnordered::new();
            for (idx, item) in items.iter().enumerate() {
                let (state, sem) = (&state, &sem);
                futs.push(async move {
                    let _permit = sem.acquire().await.ok();
                    let resp = dispatch_message(
                        &state.client,
                        &state.search_client,
                        &state.watches,
                        &state.fetch_sem,
                        state.rustxng_url.as_deref(),
                        item,
                    )
                    .await;
                    (idx, resp)
                });
            }
            let mut indexed = Vec::with_capacity(items.len());
            while let Some((idx, resp)) = futs.next().await {
                if let Some(resp) = resp {
                    indexed.push((idx, resp));
                }
            }
            indexed.sort_unstable_by_key(|&(idx, _)| idx);
            let responses: Vec<Value> = indexed.into_iter().map(|(_, resp)| resp).collect();
            if responses.is_empty() {
                StatusCode::ACCEPTED.into_response()
            } else {
                (StatusCode::OK, Json(Value::Array(responses))).into_response()
            }
        }
        Value::Object(_) => match dispatch_message(
            &state.client,
            &state.search_client,
            &state.watches,
            &state.fetch_sem,
            state.rustxng_url.as_deref(),
            &msg,
        )
        .await
        {
            Some(resp) => (StatusCode::OK, Json(resp)).into_response(),
            None => StatusCode::ACCEPTED.into_response(),
        },
        _ => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32600, "message": "invalid request" }
            })),
        )
            .into_response(),
    }
}

pub async fn http_method_not_allowed(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    if let Some(r) = auth_guard(&state, &headers) {
        return r;
    }
    (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")]).into_response()
}

pub async fn run_stdio(
    client: FetchClient,
    watches: WatchStore,
    rustxng_url: Option<String>,
) -> std::io::Result<()> {
    let mut stdin = BufReader::new(tokio::io::stdin());
    let mut stdout = tokio::io::stdout();
    let search_client = rustxng_client().map_err(std::io::Error::other)?;
    let mut buf = Vec::new();
    let fetch_sem = Arc::new(Semaphore::new(GLOBAL_FETCH_LIMIT));

    loop {
        buf.clear();
        let n = {
            use tokio::io::AsyncReadExt;
            (&mut stdin)
                .take((MAX_MCP_LINE_BYTES + 1) as u64)
                .read_until(b'\n', &mut buf)
                .await?
        };
        if n == 0 {
            break;
        }
        if buf.len() > MAX_MCP_LINE_BYTES {
            // Drain remainder of oversized line to keep framing intact.
            while !buf.ends_with(b"\n") {
                buf.clear();
                let d = stdin.read_until(b'\n', &mut buf).await?;
                if d == 0 {
                    break;
                }
            }
            let err = json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32600, "message": "request exceeds 4 MiB limit" }
            });
            let mut out = serde_json::to_string(&err).unwrap_or_default();
            out.push('\n');
            stdout.write_all(out.as_bytes()).await?;
            stdout.flush().await?;
            continue;
        }
        let Ok(line) = std::str::from_utf8(&buf) else {
            let err = json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32700, "message": "invalid utf-8" }
            });
            let mut out = serde_json::to_string(&err).unwrap_or_default();
            out.push('\n');
            stdout.write_all(out.as_bytes()).await?;
            stdout.flush().await?;
            continue;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            let err = json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32700, "message": "parse error" }
            });
            let mut out = serde_json::to_string(&err).unwrap_or_default();
            out.push('\n');
            stdout.write_all(out.as_bytes()).await?;
            stdout.flush().await?;
            continue;
        };
        let Some(resp) = dispatch_message(
            &client,
            &search_client,
            &watches,
            &fetch_sem,
            rustxng_url.as_deref(),
            &msg,
        )
        .await
        else {
            continue;
        };
        let mut out = serde_json::to_string(&resp).unwrap_or_default();
        out.push('\n');
        stdout.write_all(out.as_bytes()).await?;
        stdout.flush().await?;
    }
    Ok(())
}

async fn dispatch_message(
    client: &FetchClient,
    search_client: &SearchClient,
    watches: &WatchStore,
    fetch_sem: &Arc<Semaphore>,
    rustxng_url: Option<&str>,
    msg: &Value,
) -> Option<Value> {
    if !msg.is_object() {
        return Some(json!({
            "jsonrpc": "2.0",
            "id": Value::Null,
            "error": { "code": -32600, "message": "invalid request" }
        }));
    }
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or(Value::Null);

    let result = match method {
        "initialize" => {
            let requested = params.get("protocolVersion").and_then(Value::as_str);
            let version = requested
                .filter(|v| SUPPORTED_PROTOCOL_VERSIONS.contains(v))
                .unwrap_or(PROTOCOL_VERSION);
            Ok(json!({
                "protocolVersion": version,
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "rustcrawl",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }))
        }
        "notifications/initialized" | "initialized" => return None,
        "ping" => Ok(json!({})),
        "tools/list" => Ok(tool_list(rustxng_url.is_some())),
        "tools/call" => {
            call_tool(
                client,
                search_client,
                watches,
                fetch_sem,
                rustxng_url,
                &params,
            )
            .await
        }
        "" => Err((-32600, "missing method".to_string())),
        _ => Err((-32601, format!("method not found: {method}"))),
    };

    let id = id?;
    Some(match result {
        Ok(res) => json!({ "jsonrpc": "2.0", "id": id, "result": res }),
        Err((code, message)) => {
            json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
        }
    })
}

fn tool_list(has_search: bool) -> Value {
    let mut tools = vec![
        json!({
            "name": "fetch_page",
            "description": "Fetch a public URL and extract clean Markdown, metadata, links, and JSON-LD in a single zero-DOM C11+AVX2 pass.",
            "inputSchema": {
                "type": "object",
                "required": ["url"],
                "properties": {
                    "url": { "type": "string" },
                    "mode": { "type": "string", "enum": ["markdown", "text", "full"], "default": "markdown" },
                    "only_main": { "type": "boolean", "default": true },
                    "chunks": { "type": "boolean", "default": false },
                    "max_bytes": { "type": "integer", "minimum": 256, "maximum": 4194304 },
                    "tier": { "type": "string", "enum": ["auto", "http", "browser", "headed"], "default": "auto" },
                    "outline": { "type": "boolean", "default": false, "description": "Return the heading outline" },
                    "section": { "type": "string", "description": "Extract one section by heading spec" },
                    "query": { "type": "string", "description": "Relevance-ranked passages around the query" },
                    "tables": { "type": "boolean", "default": false, "description": "Extract GFM tables" },
                    "select": { "type": "string", "description": "CSS-select a fragment" },
                    "max_chars": { "type": "integer", "minimum": 1, "description": "Truncate output to N characters" },
                    "token_budget": { "type": "integer", "minimum": 1, "description": "Truncate output to ~N tokens" },
                    "wrap_untrusted": { "type": "boolean", "default": false, "description": "Wrap output in untrusted-content markers" },
                    "archive_fallback": { "type": "boolean", "default": false, "description": "Retry via archive.org on failure" },
                    "keep_title": { "type": "boolean", "default": false, "description": "Keep the page <title> in output" },
                    "no_js": { "type": "boolean", "default": false, "description": "Disable the JS sandbox tier" }
                }
            }
        }),
        json!({
            "name": "discover_site",
            "description": "Discover URLs on a site via robots.txt sitemaps, XML/gzip indexes, and seed links.",
            "inputSchema": {
                "type": "object",
                "required": ["url"],
                "properties": {
                    "url": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 5000, "default": 200 },
                    "filter": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "crawl_site",
            "description": "Crawl a site with priority frontier, per-host Crawl-delay, and SimHash64 near-duplicate suppression.",
            "inputSchema": {
                "type": "object",
                "required": ["url"],
                "properties": {
                    "url": { "type": "string" },
                    "pages": { "type": "integer", "minimum": 1, "maximum": 100, "default": 10 },
                    "depth": { "type": "integer", "minimum": 0, "maximum": 5, "default": 2 },
                    "only_main": { "type": "boolean", "default": true },
                    "follow_seed_redirect": { "type": "boolean", "default": false },
                    "include": { "type": "array", "items": { "type": "string" } },
                    "exclude": { "type": "array", "items": { "type": "string" } }
                }
            }
        }),
        json!({
            "name": "watch_page",
            "description": "Fetch a page, compare against the previous snapshot, and return an LCS line diff.",
            "inputSchema": {
                "type": "object",
                "required": ["url"],
                "properties": {
                    "url": { "type": "string" },
                    "only_main": { "type": "boolean", "default": true }
                }
            }
        }),
    ];
    if has_search {
        tools.push(json!({
            "name": "search_and_read",
            "description": "Search via RustXNG and return hits, suggestions, answers, and diagnostics. Optionally fetch and extract the top pages in parallel.",
            "inputSchema": {
                "type": "object",
                "required": ["query"],
                "properties": {
                    "query": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 20, "default": 5 },
                    "lang": { "type": "string" },
                    "categories": { "type": "string" },
                    "time_range": { "type": "string" },
                    "engines": { "type": "string" },
                    "safesearch": { "type": "integer", "minimum": 0, "maximum": 2 },
                    "pageno": { "type": "integer", "minimum": 1, "maximum": 20 },
                    "include_domains": { "type": "array", "items": { "type": "string" } },
                    "exclude_domains": { "type": "array", "items": { "type": "string" } },
                    "search_mode": { "type": "string", "description": "RustXNG search mode" },
                    "strategy": { "type": "string" },
                    "explain": { "type": "boolean", "default": false },
                    "include_evidence": { "type": "boolean", "default": false },
                    "fetch_content": { "type": "boolean", "default": true },
                    "mode": { "type": "string", "enum": ["markdown", "text", "full"], "default": "markdown", "description": "Page extraction mode" },
                    "only_main": { "type": "boolean", "default": true },
                    "chunks": { "type": "boolean", "default": false },
                    "max_bytes": { "type": "integer", "minimum": 256, "maximum": 4194304, "default": 131072 },
                    "concurrency": { "type": "integer", "minimum": 1, "maximum": 6, "default": 6 }
                }
            }
        }));
    }
    json!({ "tools": tools })
}

fn text_result(payload: Value, is_error: bool) -> Result<Value, (i32, String)> {
    Ok(json!({
        "content": [{ "type": "text", "text": serde_json::to_string_pretty(&payload).unwrap_or_default() }],
        "isError": is_error,
    }))
}

async fn call_tool(
    client: &FetchClient,
    search_client: &SearchClient,
    watches: &WatchStore,
    fetch_sem: &Arc<Semaphore>,
    rustxng_url: Option<&str>,
    params: &Value,
) -> Result<Value, (i32, String)> {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    match name {
        "fetch_page" => {
            let Some(url) = args.get("url").and_then(Value::as_str) else {
                return text_result(json!({ "error": "missing url" }), true);
            };
            let mode = match args.get("mode").and_then(Value::as_str) {
                Some("text") => ExtractMode::Text,
                Some("full") => ExtractMode::Full,
                _ => ExtractMode::Markdown,
            };
            let only_main = args
                .get("only_main")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let chunks = args.get("chunks").and_then(Value::as_bool).unwrap_or(false);
            let max_bytes = args
                .get("max_bytes")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(512 * 1024)
                .clamp(256, 4 * 1024 * 1024);
            let req = FetchReq {
                url: url.to_string(),
                mode,
                only_main,
                chunks,
                max_bytes: Some(max_bytes),
                tier: args.get("tier").and_then(Value::as_str).map(str::to_string),
                outline: args
                    .get("outline")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                section: args
                    .get("section")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                query: args
                    .get("query")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                tables: args.get("tables").and_then(Value::as_bool).unwrap_or(false),
                select: args
                    .get("select")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                max_chars: args
                    .get("max_chars")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize),
                token_budget: args
                    .get("token_budget")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize),
                wrap_untrusted: args
                    .get("wrap_untrusted")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                archive_fallback: args
                    .get("archive_fallback")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                keep_title: args.get("keep_title").and_then(Value::as_bool),
                no_js: args.get("no_js").and_then(Value::as_bool).unwrap_or(false),
                ..Default::default()
            };
            if req.wants_auto() {
                let _permit = match fetch_sem.acquire().await {
                    Ok(p) => p,
                    Err(_) => return text_result(json!({ "error": "server shutting down" }), true),
                };
                if let Err(e) = validate_remote_url(client, url) {
                    return text_result(
                        json!({ "error": e.to_string(), "code": e.code().as_str() }),
                        true,
                    );
                }
                let opts = match auto_opts_from_req(client.config(), &req) {
                    Ok(o) => o,
                    Err(e) => {
                        return text_result(json!({ "error": e, "code": "invalid_input" }), true);
                    }
                };
                let ctx = match AutoContext::new(&server_auto_opts(client.config())) {
                    Ok(c) => c,
                    Err(e) => return text_result(json!({ "error": e }), true),
                };
                let report = run_auto_one(&ctx, url, None, &opts).await;
                ctx.shutdown().await;
                return if report.ok {
                    text_result(json!(report_to_doc(report, req.mode, req.chunks)), false)
                } else {
                    let message = report
                        .error_message
                        .unwrap_or_else(|| "extraction failed".into());
                    text_result(
                        json!({ "error": message, "error_kind": format!("{:?}", report.error_kind) }),
                        true,
                    )
                };
            }
            match fetch_one_doc(client, fetch_sem, url, mode, only_main, chunks, max_bytes).await {
                Ok(doc) => text_result(json!(doc), false),
                Err(e) => text_result(json!({ "error": e }), true),
            }
        }
        "discover_site" => {
            let Some(url) = args.get("url").and_then(Value::as_str) else {
                return text_result(json!({ "error": "missing url" }), true);
            };
            let opts = DiscoverOpts {
                limit: args.get("limit").and_then(Value::as_u64).unwrap_or(200) as usize,
                filter: args
                    .get("filter")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                ..Default::default()
            };
            match discover_site(client, url, &opts).await {
                Ok(report) => text_result(json!(report), false),
                Err(e) => text_result(json!({ "error": e.to_string() }), true),
            }
        }
        "crawl_site" => {
            let Some(url) = args.get("url").and_then(Value::as_str) else {
                return text_result(json!({ "error": "missing url" }), true);
            };
            let pages = args
                .get("pages")
                .and_then(Value::as_u64)
                .unwrap_or(10)
                .clamp(1, 100) as usize;
            let depth = args
                .get("depth")
                .and_then(Value::as_u64)
                .unwrap_or(2)
                .min(5) as usize;
            let only_main = args
                .get("only_main")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let follow_seed_redirect = args
                .get("follow_seed_redirect")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let include = str_array(&args, "include");
            let exclude = str_array(&args, "exclude");
            let opts = CrawlOpts {
                pages,
                depth,
                only_main,
                follow_seed_redirect,
                include,
                exclude,
                ..Default::default()
            };
            let (tx, mut rx) = mpsc::channel(64);
            let c = client.clone();
            let seed = url.to_string();
            // Reserve the crawl's whole fan-out from the global fetch budget.
            let Ok(permits) = fetch_sem
                .clone()
                .acquire_many_owned(opts.concurrency as u32)
                .await
            else {
                return text_result(json!({ "error": "server shutting down" }), true);
            };
            let handle = tokio::spawn(async move {
                let _permits = permits;
                run_crawl(&c, &seed, &opts, Arc::new(AtomicBool::new(false)), tx).await
            });
            let mut items = Vec::new();
            let mut errors = Vec::new();
            while let Some(ev) = rx.recv().await {
                match ev {
                    PageResult::Ok { doc, depth, .. } => {
                        items.push(json!({ "url": doc.url, "depth": depth, "title": doc.meta.title, "content": doc.content }));
                    }
                    PageResult::Error {
                        url,
                        depth,
                        code,
                        message,
                    } => {
                        errors.push(
                            json!({ "url": url, "depth": depth, "code": code, "message": message }),
                        );
                    }
                    PageResult::Duplicate { .. } => {}
                }
            }
            match handle.await {
                Ok(Ok(summary)) => {
                    let mut out = json!({ "summary": summary, "pages": items });
                    if !errors.is_empty() {
                        out["errors"] = Value::Array(errors);
                    }
                    text_result(out, false)
                }
                Ok(Err(e)) => text_result(json!({ "error": e.to_string() }), true),
                Err(_) => text_result(json!({ "error": "crawl task failed" }), true),
            }
        }
        "watch_page" => {
            let Some(url) = args.get("url").and_then(Value::as_str) else {
                return text_result(json!({ "error": "missing url" }), true);
            };
            let only_main = args
                .get("only_main")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let scope =
                rc_engine::watch_scope(ExtractMode::Markdown, &HashMap::new(), &[], &[], None);
            let (if_none_match, if_modified_since) =
                watches.validators_scoped(url, only_main, &scope);
            match fetch_one_doc_conditional(
                client,
                fetch_sem,
                url,
                ExtractMode::Markdown,
                only_main,
                false,
                512 * 1024,
                if_none_match,
                if_modified_since,
            )
            .await
            {
                Ok((doc, true)) => text_result(
                    json!({
                        "not_modified": true,
                        "diff": {
                            "url": doc.url,
                            "status": "unchanged",
                            "recorded_at": chrono::Utc::now().to_rfc3339(),
                            "hamming_distance": 0,
                        },
                        "title": doc.meta.title,
                    }),
                    false,
                ),
                Ok((doc, false)) => {
                    let (doc, diff) = record_watch_scoped(watches, doc, only_main, scope).await;
                    text_result(json!({ "diff": diff, "title": doc.meta.title }), false)
                }
                Err(e) => text_result(json!({ "error": e }), true),
            }
        }
        "search_and_read" => {
            let Some(base) = rustxng_url else {
                return text_result(json!({ "error": "RUSTXNG_URL is not configured" }), true);
            };
            let default_fetch = args.get("fetch_content").is_none();
            let mut sq: SearchQuery = match serde_json::from_value(args) {
                Ok(q) => q,
                Err(e) => return text_result(json!({ "error": e.to_string() }), true),
            };
            if sq.stream {
                return text_result(json!({ "error": "stream is unsupported over MCP" }), true);
            }
            sq.fetch_content |= default_fetch;
            sq.limit = sq.limit.clamp(1, 20);
            let mut response = match query_rustxng_rich(search_client, base, &sq).await {
                Ok(r) => r,
                Err(e) => return text_result(json!({ "error": e.to_string() }), true),
            };
            if sq.fetch_content {
                let hits = &mut response.hits;
                let max_bytes = sq
                    .max_bytes
                    .unwrap_or(128 * 1024)
                    .clamp(256, 4 * 1024 * 1024);
                let sem = Arc::new(Semaphore::new(sq.concurrency.unwrap_or(6).clamp(1, 6)));
                let mut futs = FuturesUnordered::new();
                for (idx, hit) in hits.iter().enumerate() {
                    let c = client.clone();
                    let global = fetch_sem.clone();
                    let u = hit.url.clone();
                    let sem_c = sem.clone();
                    futs.push(async move {
                        let Ok(_p) = sem_c.acquire_owned().await else {
                            return (idx, Err("cancelled".to_string()));
                        };
                        (
                            idx,
                            fetch_one_doc(
                                &c,
                                &global,
                                &u,
                                sq.mode,
                                sq.only_main,
                                sq.chunks,
                                max_bytes,
                            )
                            .await,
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
            text_result(json!(response), false)
        }
        other => Err((-32602, format!("unknown tool: {other}"))),
    }
}

fn str_array(args: &Value, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

async fn fetch_one_doc(
    client: &FetchClient,
    fetch_sem: &Semaphore,
    url: &str,
    mode: ExtractMode,
    only_main: bool,
    chunks: bool,
    max_bytes: usize,
) -> Result<rc_engine::Document, String> {
    fetch_one_doc_conditional(
        client, fetch_sem, url, mode, only_main, chunks, max_bytes, None, None,
    )
    .await
    .map(|(doc, _)| doc)
}

#[allow(clippy::too_many_arguments)]
async fn fetch_one_doc_conditional(
    client: &FetchClient,
    fetch_sem: &Semaphore,
    url: &str,
    mode: ExtractMode,
    only_main: bool,
    chunks: bool,
    max_bytes: usize,
    if_none_match: Option<String>,
    if_modified_since: Option<String>,
) -> Result<(rc_engine::Document, bool), String> {
    let _permit = fetch_sem
        .acquire()
        .await
        .map_err(|_| "server shutting down".to_string())?;
    let hdrs = FetchHeaders {
        custom: HashMap::new(),
        if_none_match,
        if_modified_since,
    };
    let resp = client
        .get(url, &hdrs, None, None)
        .await
        .map_err(|e| e.to_string())?;
    let mut not_modified = false;
    let mut doc = match resp.payload {
        Payload::NotModified => {
            not_modified = true;
            Ok(rc_engine::Document {
                url: resp.url,
                meta: rc_engine::Meta {
                    status: Some(304),
                    etag: resp.etag.clone(),
                    last_modified: resp.last_modified.clone(),
                    ..Default::default()
                },
                ..Default::default()
            })
        }
        Payload::Html {
            body,
            content_type,
            x_robots,
            link,
        } => {
            let final_url = resp.url;
            tokio::task::spawn_blocking(move || {
                parse_html_document(
                    &final_url,
                    &body,
                    ParseOpts {
                        mode,
                        only_main,
                        max_bytes,
                        include_chunks: chunks,
                        x_robots_tag: x_robots.as_deref(),
                        link_header: link.as_deref(),
                    },
                )
                .map(|mut d| {
                    d.meta.content_type = Some(content_type);
                    d
                })
                .map_err(|e| e.to_string())
            })
            .await
            .map_err(|_| "html parser task panicked".to_string())?
        }
        Payload::Text { body, content_type } => tokio::task::spawn_blocking(move || {
            render_text_document_with_chunks(&resp.url, &content_type, &body, max_bytes, chunks)
        })
        .await
        .map_err(|_| "text renderer task panicked".to_string()),
        Payload::Binary {
            content_type,
            bytes,
        } if rc_engine::is_pdf(&content_type, &bytes) => {
            rc_engine::extract_pdf_document(&resp.url, &bytes, max_bytes, chunks)
                .await
                .map_err(|e| e.to_string())
        }
        _ => Err("unsupported binary content type".into()),
    }?;
    if !not_modified {
        doc.meta.status = Some(resp.status);
    }
    doc.meta.etag = resp.etag;
    doc.meta.last_modified = resp.last_modified;
    Ok((doc, not_modified))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn watch_page_records_validators() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(|| async {
                (
                    [
                        ("etag", "\"v2\""),
                        ("last-modified", "Thu, 01 Jan 1970 00:00:00 GMT"),
                    ],
                    axum::response::Html("<p>ok</p>"),
                )
            }),
        );
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let client = FetchClient::new(rc_engine::FetchConfig {
            allow_private_for_tests: true,
            respect_robots: false,
            ..Default::default()
        })
        .unwrap();
        let store = WatchStore::default();
        let params = json!({"name":"watch_page","arguments":{"url":url}});
        let sem = Arc::new(Semaphore::new(1));
        let search = rustxng_client().unwrap();
        call_tool(&client, &search, &store, &sem, None, &params)
            .await
            .unwrap();
        assert_eq!(
            store.validators(&url, true),
            (
                Some("\"v2\"".into()),
                Some("Thu, 01 Jan 1970 00:00:00 GMT".into())
            )
        );
    }

    #[tokio::test]
    async fn fetch_tools_wait_for_global_permits() {
        let client = FetchClient::new(rc_engine::FetchConfig::default()).unwrap();
        let search = rustxng_client().unwrap();
        let store = WatchStore::default();
        let sem = Arc::new(Semaphore::new(0));
        for name in ["fetch_page", "crawl_site", "watch_page"] {
            // The blocked address fails at once when no permit is required.
            let params = json!({"name":name,"arguments":{"url":"http://127.0.0.1/"}});
            let call = call_tool(&client, &search, &store, &sem, None, &params);
            let waited = tokio::time::timeout(std::time::Duration::from_millis(100), call).await;
            assert!(waited.is_err(), "{name} ignored the fetch limit");
        }
    }

    #[tokio::test]
    async fn fetch_page_auto_rejects_local_file_paths() {
        let client = FetchClient::new(rc_engine::FetchConfig::default()).unwrap();
        let search = rustxng_client().unwrap();
        let store = WatchStore::default();
        let sem = Arc::new(Semaphore::new(1));
        for url in ["/etc/passwd", "file:///etc/passwd", "ftp://example.com/"] {
            let params = json!({
                "name": "fetch_page",
                "arguments": { "url": url, "outline": true }
            });
            let res = call_tool(&client, &search, &store, &sem, None, &params)
                .await
                .unwrap();
            assert_eq!(res["isError"], true, "{url}: {res}");
            let text = res["content"][0]["text"].as_str().unwrap();
            let parsed: Value = serde_json::from_str(text).unwrap();
            assert_eq!(parsed["code"], "invalid_input", "{url}: {parsed}");
        }
    }

    #[tokio::test]
    async fn fetch_page_auto_invalid_tier_returns_tool_error() {
        let client = FetchClient::new(rc_engine::FetchConfig::default()).unwrap();
        let search = rustxng_client().unwrap();
        let store = WatchStore::default();
        let sem = Arc::new(Semaphore::new(1));
        let params = json!({
            "name": "fetch_page",
            "arguments": { "url": "https://example.com/", "tier": "bogus" }
        });
        let res = call_tool(&client, &search, &store, &sem, None, &params)
            .await
            .unwrap();
        assert_eq!(res["isError"], true);
    }

    #[tokio::test]
    async fn watch_page_sends_conditional_validators_and_handles_304() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(|headers: HeaderMap| async move {
                let inm = headers.get("if-none-match").and_then(|v| v.to_str().ok());
                let ims = headers
                    .get("if-modified-since")
                    .and_then(|v| v.to_str().ok());
                if inm == Some("\"v2\"") && ims == Some("Thu, 01 Jan 1970 00:00:00 GMT") {
                    StatusCode::NOT_MODIFIED.into_response()
                } else {
                    (
                        [
                            ("etag", "\"v2\""),
                            ("last-modified", "Thu, 01 Jan 1970 00:00:00 GMT"),
                        ],
                        axum::response::Html("<p>ok</p>"),
                    )
                        .into_response()
                }
            }),
        );
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let client = FetchClient::new(rc_engine::FetchConfig {
            allow_private_for_tests: true,
            respect_robots: false,
            ..Default::default()
        })
        .unwrap();
        let store = WatchStore::default();
        let sem = Arc::new(Semaphore::new(1));
        let search = rustxng_client().unwrap();
        let params = json!({ "name": "watch_page", "arguments": { "url": url } });

        let first = call_tool(&client, &search, &store, &sem, None, &params)
            .await
            .unwrap();
        assert_eq!(first["isError"], false);

        let second = call_tool(&client, &search, &store, &sem, None, &params)
            .await
            .unwrap();
        assert_eq!(second["isError"], false);
        let parsed: Value =
            serde_json::from_str(second["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(parsed["not_modified"], true);
        assert_eq!(parsed["diff"]["status"], "unchanged");
    }

    #[test]
    fn tool_list_exposes_keep_title() {
        let tools = tool_list(false);
        let fetch = tools["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "fetch_page")
            .unwrap();
        assert!(
            fetch["inputSchema"]["properties"]
                .get("keep_title")
                .is_some()
        );
    }
}
