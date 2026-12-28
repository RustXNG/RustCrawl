mod api;
mod auto_cli;
mod bench;
mod firecrawl;
mod mcp;
mod ratelimit;
mod state;
mod update;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use rc_engine::crawl::{CrawlOpts, PageResult, run_crawl};
use rc_engine::doc::{
    ExtractMode, ParseOpts, parse_html_document, render_text_document_with_chunks,
};
use rc_engine::sitemap::{DiscoverOpts, discover_site};
use rc_engine::{FetchClient, FetchConfig, FetchHeaders, Payload, WatchStore};
use tokio::sync::mpsc;
use tracing_subscriber::EnvFilter;

use crate::state::AppState;

fn usage() {
    eprintln!(
        "rustcrawl {} — Zero-DOM streaming web crawler (Rust + C11 + x86_64 AVX2/FMA ASM)\n\
\n\
USAGE:\n\
  rustcrawl auto <url|file>... [OPTIONS]\n\
  rustcrawl map <url> [--limit N] [--format md|json|text]\n\
  rustcrawl daemon <status|stop>\n\
  rustcrawl serve [--bind 127.0.0.1:8080] [--watch-file FILE] [--runs-file FILE] [--rustxng-url URL] [--renderer-cmd CMD] [--proxy URL] [--allow-private-proxy] [--allow-cidr CIDR] [--trust-proxy-headers] [--no-robots]\n\
  rustcrawl mcp [--watch-file FILE] [--rustxng-url URL] [--proxy URL] [--allow-private-proxy] [--allow-cidr CIDR] [--no-robots]\n\
  rustcrawl fetch <url> [--mode markdown|text|full] [--chunks] [--full-page] [--proxy URL] [--allow-private-proxy] [--allow-cidr CIDR] [--no-robots]\n\
  rustcrawl crawl <url> [--pages N] [--depth D] [--concurrency C] [--mode markdown|text] [--follow-seed-redirect] [--proxy URL] [--allow-private-proxy] [--allow-cidr CIDR] [--no-robots]\n\
  rustcrawl discover <url> [--limit N] [--filter KEYWORD] [--proxy URL] [--allow-private-proxy] [--allow-cidr CIDR] [--no-robots]\n\
  rustcrawl watch <url> [--watch-file FILE] [--mode markdown|text|full] [--full-page] [--proxy URL] [--allow-private-proxy] [--allow-cidr CIDR] [--no-robots]\n\
  rustcrawl update [--check] [--from REPO_DIR]\n\
  rustcrawl bench\n\
\n\
ENV:\n\
  RUSTCRAWL_PROXY                Optional egress proxy URL (http/https/socks5/socks5h)\n\
  RUSTCRAWL_ALLOW_PRIVATE_PROXY  Set to 1/true to delegate destination IP checks to the configured proxy\n\
  RUSTCRAWL_ALLOWED_CIDRS        Optional comma-separated trusted CIDRs (e.g. 198.18.0.0/15)\n\
  RUSTCRAWL_TRUST_PROXY_HEADERS  Set to 1/true to trust X-Forwarded-For for unauthenticated rate-limit buckets\n\
  RUSTCRAWL_TOKEN                Optional Bearer token for HTTP endpoints\n\
  RUSTCRAWL_KEYS                 Optional comma-separated Bearer API keys\n\
  RUSTCRAWL_RATE_LIMIT           Optional requests/minute per API key or IP\n\
  RUSTCRAWL_RUNS_FILE            Optional path for persistent async run history\n\
  RUSTCRAWL_RENDERER_CMD         Optional executable invoked on SPA pages (URL passed as argv[1])\n\
  RUSTCRAWL_LLM_URL              Optional OpenAI-compatible base URL for /v1/extract\n\
  RUSTCRAWL_LLM_KEY              Optional Bearer key for RUSTCRAWL_LLM_URL\n\
  RUSTCRAWL_LLM_MODEL            Optional model name for RUSTCRAWL_LLM_URL\n\
  RUSTXNG_URL                    Optional RustXNG base URL for /search and search_and_read\n\
  RUSTXNG_TOKEN                  Optional Bearer token sent to RUSTXNG_URL\n",
        env!("CARGO_PKG_VERSION")
    );
}

fn build_runtime(limit: usize) -> tokio::runtime::Runtime {
    let cpus = if limit == 1 {
        1
    } else {
        std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(2)
            .min(limit)
    };
    if cpus <= 1 {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime init failed")
    } else {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(cpus)
            .enable_all()
            .build()
            .expect("tokio runtime init failed")
    }
}

fn init_tracing(cmd: &str) {
    if cmd == "mcp" {
        return;
    }
    // auto/map/daemon print pure Markdown/JSON/NDJSON; keep logs at error level.
    let default_filter = if matches!(cmd, "auto" | "map" | "daemon") {
        "error"
    } else {
        "info"
    };
    if std::env::var_os("RUST_LOG").is_none() {
        let level = if default_filter == "error" {
            tracing::Level::ERROR
        } else {
            tracing::Level::INFO
        };
        tracing_subscriber::fmt().with_max_level(level).init();
        return;
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_filter)),
        )
        .init();
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Route the daemon worker before tracing init so the socket path stays stable.
    if args.first().map(String::as_str) == Some(rc_engine::daemon::worker_arg()) {
        build_runtime(usize::MAX).block_on(auto_cli::run_worker(&args));
    }
    let Some(cmd) = args.first().map(String::as_str) else {
        usage();
        return;
    };
    match cmd {
        "bench" => bench::run(),
        "-h" | "--help" | "help" => usage(),
        "auto" | "map" | "daemon" | "serve" | "mcp" | "fetch" | "crawl" | "discover" | "watch"
        | "update" => {
            init_tracing(cmd);
            let rest = &args[1..];
            if cmd == "auto" {
                return auto_cli::run_auto(rest);
            }
            let limit = match cmd {
                "serve" | "mcp" | "crawl" | "daemon" => usize::MAX,
                _ => 1,
            };
            build_runtime(limit).block_on(async {
                match cmd {
                    "map" => auto_cli::run_map(rest).await,
                    "daemon" => auto_cli::run_daemon(rest).await,
                    "serve" => cmd_serve(rest).await,
                    "mcp" => cmd_mcp(rest).await,
                    "fetch" => cmd_fetch(rest).await,
                    "crawl" => cmd_crawl(rest).await,
                    "discover" => cmd_discover(rest).await,
                    "watch" => cmd_watch(rest).await,
                    "update" => update::run(rest).await,
                    _ => unreachable!(),
                }
            });
        }
        other => {
            eprintln!("unknown subcommand: {other}");
            usage();
            std::process::exit(2);
        }
    }
}

fn flag(args: &[String], name: &str) -> Option<String> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == name {
            return it.next().cloned();
        }
        if let Some(v) = a.strip_prefix(&format!("{name}=")) {
            return Some(v.to_string());
        }
    }
    None
}

fn flags(args: &[String], name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == name {
            if let Some(v) = it.next() {
                out.push(v.clone());
            }
        } else if let Some(v) = a.strip_prefix(&format!("{name}=")) {
            out.push(v.to_string());
        }
    }
    out
}

fn env_truthy(key: &str) -> bool {
    std::env::var(key).is_ok_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn fetch_config_from_args(args: &[String]) -> FetchConfig {
    let proxy = flag(args, "--proxy")
        .or_else(|| std::env::var("RUSTCRAWL_PROXY").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let allow_private_proxy = args.iter().any(|a| a == "--allow-private-proxy")
        || env_truthy("RUSTCRAWL_ALLOW_PRIVATE_PROXY");
    let mut raw_cidrs = flags(args, "--allow-cidr");
    if let Ok(env_cidrs) = std::env::var("RUSTCRAWL_ALLOWED_CIDRS") {
        for part in env_cidrs.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                raw_cidrs.push(trimmed.to_string());
            }
        }
    }
    let mut allowed_cidrs = Vec::with_capacity(raw_cidrs.len());
    for raw in raw_cidrs {
        match raw.parse::<rc_engine::IpNet>() {
            Ok(net) => allowed_cidrs.push(net),
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(2);
            }
        }
    }
    FetchConfig {
        respect_robots: !args.iter().any(|a| a == "--no-robots"),
        proxy,
        allow_private_proxy,
        allowed_cidrs,
        ..Default::default()
    }
}

fn build_client(args: &[String]) -> FetchClient {
    match FetchClient::new(fetch_config_from_args(args)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    }
}

async fn cmd_mcp(args: &[String]) {
    let watch_file = flag(args, "--watch-file").map(PathBuf::from);
    let rustxng_url = flag(args, "--rustxng-url").or_else(|| std::env::var("RUSTXNG_URL").ok());
    let client = build_client(args);
    if let Err(e) = mcp::run_stdio(client, WatchStore::new(watch_file), rustxng_url).await {
        eprintln!("mcp error: {e}");
        std::process::exit(1);
    }
}

async fn cmd_serve(args: &[String]) {
    let bind: SocketAddr = flag(args, "--bind")
        .unwrap_or_else(|| "127.0.0.1:8080".into())
        .parse()
        .expect("invalid --bind address");
    let watch_file = flag(args, "--watch-file").map(PathBuf::from);
    let runs_file = flag(args, "--runs-file")
        .or_else(|| std::env::var("RUSTCRAWL_RUNS_FILE").ok())
        .map(PathBuf::from);
    let rustxng_url = flag(args, "--rustxng-url").or_else(|| std::env::var("RUSTXNG_URL").ok());
    let renderer_cmd =
        flag(args, "--renderer-cmd").or_else(|| std::env::var("RUSTCRAWL_RENDERER_CMD").ok());
    let auth = ratelimit::ApiAuth::from_env();
    let limiter = ratelimit::RateLimiter::from_env();
    let llm = rc_engine::LlmConfig::from_env();
    let client = build_client(args);

    let bind_host = bind.ip().to_string();
    if !auth.is_enabled() && !bind.ip().is_loopback() {
        tracing::warn!(
            "binding to non-loopback address {bind} without RUSTCRAWL_TOKEN/RUSTCRAWL_KEYS; set a token for remote access"
        );
    }
    let trust_proxy_headers = args.iter().any(|a| a == "--trust-proxy-headers")
        || env_truthy("RUSTCRAWL_TRUST_PROXY_HEADERS");
    let state = AppState::new(client, WatchStore::new(watch_file), None, rustxng_url)
        .with_auth(auth)
        .with_limiter(limiter)
        .with_runs_file(runs_file)
        .with_llm(llm)
        .with_renderer_cmd(renderer_cmd)
        .with_bind_host(bind_host)
        .with_trust_proxy_headers(trust_proxy_headers);
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .expect("bind failed");
    tracing::info!(
        "rustcrawl {} listening on http://{bind} (native_active={})",
        env!("CARGO_PKG_VERSION"),
        rc_native::native_active()
    );
    let app = api::router(state).into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .expect("server error");
}

async fn cmd_fetch(args: &[String]) {
    let Some(url) = args.first() else {
        eprintln!("missing <url>");
        std::process::exit(2);
    };
    let mode = match flag(args, "--mode").as_deref() {
        Some("text") => ExtractMode::Text,
        Some("full") => ExtractMode::Full,
        _ => ExtractMode::Markdown,
    };
    let only_main = !args.iter().any(|a| a == "--full-page");
    let chunks = args.iter().any(|a| a == "--chunks");
    let client = build_client(args);
    let resp = match client.get(url, &FetchHeaders::default(), None, None).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    };
    let doc = match resp.payload {
        Payload::Html {
            body,
            x_robots,
            link,
            ..
        } => parse_html_document(
            &resp.url,
            &body,
            ParseOpts {
                mode,
                only_main,
                max_bytes: 2 * 1024 * 1024,
                include_chunks: chunks,
                x_robots_tag: x_robots.as_deref(),
                link_header: link.as_deref(),
            },
        )
        .expect("parse failed"),
        Payload::Text { body, content_type } => render_text_document_with_chunks(
            &resp.url,
            &content_type,
            &body,
            2 * 1024 * 1024,
            chunks,
        ),
        Payload::Binary {
            content_type,
            bytes,
        } if rc_engine::is_pdf(&content_type, &bytes) => {
            rc_engine::extract_pdf_document(&resp.url, &bytes, 2 * 1024 * 1024, chunks)
                .await
                .expect("pdf extract failed")
        }
        _ => {
            eprintln!("unsupported binary response");
            std::process::exit(1);
        }
    };
    println!("{}", serde_json::to_string_pretty(&doc).unwrap());
}

async fn cmd_crawl(args: &[String]) {
    let Some(url) = args.first() else {
        eprintln!("missing <url>");
        std::process::exit(2);
    };
    let mode = match flag(args, "--mode").as_deref() {
        Some("text") => ExtractMode::Text,
        _ => ExtractMode::Markdown,
    };
    let opts = CrawlOpts {
        pages: flag(args, "--pages")
            .and_then(|s| s.parse().ok())
            .unwrap_or(20),
        depth: flag(args, "--depth")
            .and_then(|s| s.parse().ok())
            .unwrap_or(2),
        concurrency: flag(args, "--concurrency")
            .and_then(|s| s.parse().ok())
            .unwrap_or(8),
        mode,
        follow_seed_redirect: args.iter().any(|a| a == "--follow-seed-redirect"),
        ..Default::default()
    };
    let client = build_client(args);
    let (tx, mut rx) = mpsc::channel::<PageResult>(64);
    let seed = url.clone();
    let handle = tokio::spawn(async move {
        run_crawl(&client, &seed, &opts, Arc::new(AtomicBool::new(false)), tx).await
    });
    while let Some(item) = rx.recv().await {
        println!("{}", serde_json::to_string(&item).unwrap());
    }
    match handle.await.unwrap() {
        Ok(summary) => {
            eprintln!("{}", serde_json::to_string(&summary).unwrap());
            if summary.fetched == 0 && summary.errors > 0 {
                std::process::exit(1);
            }
        }
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    }
}

async fn cmd_discover(args: &[String]) {
    let Some(url) = args.first() else {
        eprintln!("missing <url>");
        std::process::exit(2);
    };
    let opts = DiscoverOpts {
        limit: flag(args, "--limit")
            .and_then(|s| s.parse().ok())
            .unwrap_or(500),
        filter: flag(args, "--filter"),
        ..Default::default()
    };
    let client = build_client(args);
    match discover_site(&client, url, &opts).await {
        Ok(report) => println!("{}", serde_json::to_string_pretty(&report).unwrap()),
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    }
}

async fn cmd_watch(args: &[String]) {
    let Some(url) = args.first() else {
        eprintln!("missing <url>");
        std::process::exit(2);
    };
    let mode = match flag(args, "--mode").as_deref() {
        Some("text") => ExtractMode::Text,
        Some("full") => ExtractMode::Full,
        _ => ExtractMode::Markdown,
    };
    let only_main = !args.iter().any(|a| a == "--full-page");
    let store = WatchStore::new(flag(args, "--watch-file").map(PathBuf::from));
    let scope = rc_engine::watch_scope(mode, &std::collections::HashMap::new(), &[], &[], None);
    let (if_none_match, if_modified_since) = store.validators_scoped(url, only_main, &scope);
    let client = build_client(args);
    let resp = match client
        .get(
            url,
            &FetchHeaders {
                custom: std::collections::HashMap::new(),
                if_none_match,
                if_modified_since,
            },
            None,
            None,
        )
        .await
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    };
    let doc = match resp.payload {
        Payload::NotModified => {
            let diff = serde_json::json!({
                "url": resp.url,
                "status": "unchanged",
                "recorded_at": chrono::Utc::now().to_rfc3339(),
                "hamming_distance": 0,
            });
            println!("{}", serde_json::to_string_pretty(&diff).unwrap());
            return;
        }
        Payload::Html {
            body,
            x_robots,
            link,
            ..
        } => match parse_html_document(
            &resp.url,
            &body,
            ParseOpts {
                mode,
                only_main,
                max_bytes: 2 * 1024 * 1024,
                include_chunks: false,
                x_robots_tag: x_robots.as_deref(),
                link_header: link.as_deref(),
            },
        ) {
            Ok(doc) => doc,
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        },
        Payload::Text { body, content_type } => render_text_document_with_chunks(
            &resp.url,
            &content_type,
            &body,
            2 * 1024 * 1024,
            false,
        ),
        Payload::Binary {
            content_type,
            bytes,
        } if rc_engine::is_pdf(&content_type, &bytes) => {
            match rc_engine::extract_pdf_document(&resp.url, &bytes, 2 * 1024 * 1024, false).await {
                Ok(doc) => doc,
                Err(e) => {
                    eprintln!("error: {e}");
                    std::process::exit(1);
                }
            }
        }
        Payload::Binary {
            content_type,
            bytes,
        } => {
            eprintln!(
                "error: unsupported media: {content_type} ({} bytes)",
                bytes.len()
            );
            std::process::exit(1);
        }
    };
    let diff = store.record_scoped(
        &doc.url,
        only_main,
        &scope,
        &doc.xxh64,
        &doc.sha256,
        &doc.content,
        resp.etag,
        resp.last_modified,
    );
    println!("{}", serde_json::to_string_pretty(&diff).unwrap());
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    #[tokio::test]
    async fn api_health_auth_and_batch_streaming_work() {
        let client = FetchClient::new(FetchConfig::default()).unwrap();
        let state = AppState::new(client, WatchStore::default(), Some("tok".into()), None);
        let app = api::router(state.clone());

        let h = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(h.status(), StatusCode::OK);
        let hj: serde_json::Value =
            serde_json::from_slice(&h.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(hj["engine"], api::engine_name());

        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/fetch")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"url":"http://127.0.0.1/"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Batch of 12 URLs (all blocked by SSRF) completes cleanly without deadlocking.
        let urls: Vec<String> = (0..12).map(|i| format!("http://127.0.0.1/{i}")).collect();
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/batch")
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer tok")
                    .body(Body::from(
                        serde_json::json!({ "urls": urls, "stream": true }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get("content-type").unwrap(),
            "application/x-ndjson"
        );
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let text = std::str::from_utf8(&bytes).unwrap();
        assert_eq!(text.lines().count(), 12);
    }

    #[tokio::test]
    async fn blocks_dns_rebinding_without_token_and_serves_firecrawl_compat() {
        let client = FetchClient::new(FetchConfig::default()).unwrap();
        let state = AppState::new(client, WatchStore::default(), None, None)
            .with_bind_host("127.0.0.1".into());
        let app = api::router(state);

        let rebind = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/fetch")
                    .header("host", "evil.example:8080")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"url":"https://example.com/"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rebind.status(), StatusCode::FORBIDDEN);

        let fc = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/scrape")
                    .header("host", "127.0.0.1:8080")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"url":"http://127.0.0.1/"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(fc.status(), StatusCode::BAD_REQUEST);
        let body: serde_json::Value =
            serde_json::from_slice(&fc.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(body["success"], false);
        assert_eq!(body["code"], "blocked_address");
    }

    #[tokio::test]
    async fn mcp_http_endpoint_handles_jsonrpc_auth_and_ssrf() {
        let client = FetchClient::new(FetchConfig::default()).unwrap();
        let state = AppState::new(
            client,
            WatchStore::default(),
            None,
            Some("http://127.0.0.1:29483".into()),
        )
        .with_bind_host("127.0.0.1".into());
        let app = api::router(state);

        let rebind = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("host", "evil.example:8080")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rebind.status(), StatusCode::FORBIDDEN);

        let get_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/mcp")
                    .header("host", "127.0.0.1:8080")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_resp.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(get_resp.headers().get("allow").unwrap(), "POST");

        let init = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("host", "127.0.0.1:8080")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(init.status(), StatusCode::OK);
        let init_json: serde_json::Value =
            serde_json::from_slice(&init.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(init_json["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(init_json["result"]["serverInfo"]["name"], "rustcrawl");

        let notif = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("host", "127.0.0.1:8080")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(notif.status(), StatusCode::ACCEPTED);

        let batch = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("host", "127.0.0.1:8080")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"[{"jsonrpc":"2.0","id":2,"method":"tools/list"},{"jsonrpc":"2.0","method":"notifications/initialized"},{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"fetch_page","arguments":{"url":"http://127.0.0.1/"}}}]"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(batch.status(), StatusCode::OK);
        let batch_json: serde_json::Value =
            serde_json::from_slice(&batch.into_body().collect().await.unwrap().to_bytes()).unwrap();
        let arr = batch_json.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["result"]["tools"].as_array().unwrap().len(), 5);
        assert_eq!(arr[1]["result"]["isError"], true);

        let bad_json = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("host", "127.0.0.1:8080")
                    .header("content-type", "application/json")
                    .body(Body::from("{not-json"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_json.status(), StatusCode::BAD_REQUEST);
        let bad_val: serde_json::Value =
            serde_json::from_slice(&bad_json.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(bad_val["error"]["code"], -32700);
    }
}
