//! Unified 5-tier adaptive extraction pipeline integrating native C11+ASM
//! distillation, QuickJS-NG sandbox, site readers, WAF/judge, SQLite cache,
//! native Chrome CDP/daemon, archive fallback, and LLM slicing.

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio::task::JoinSet;
use url::Url;

use crate::archive::fetch_archive_fallback;
use crate::cache::{Cache, CachePolicy, CachedPage};
use crate::cdp::{
    BrowserScreen, CdpFetchOpts, CdpFetchResult, ChromeInstance, StorageState, compute_shingles,
    load_storage_state, save_storage_state, shingle_containment,
};
use crate::daemon::fetch_via_daemon;
use crate::doc::render_text_document;
use crate::embedded::{
    detect_frameset_urls, discover_framework_data_urls, extract_feed_to_html,
    extract_json_ld_to_html, extract_next_data_to_html, extract_nuxt_or_state_to_html,
    extract_rsc_flight_to_html,
};
use crate::judge::{
    AttemptRecord, FailKind, JudgeInput, exit_code, is_retryable, judge_extraction,
    judge_html_extraction,
};
use crate::net::{decode_body, decode_body_owned, validate_public_url};
use crate::office::{detect_office_kind, extract_office};
use crate::pdf_native::{PdfError, extract_pdf_native, is_pdf_bytes};
use crate::site_readers::{SiteRoute, extract_youtube_from_html, read_site, route_site};
use crate::slice::{
    DEFAULT_QUERY_CHARS, ExtractedTable, HeadingEntry, build_outline, extract_sections,
    extract_tables, filter_json_fields, format_outline, query_markdown, truncate_chars,
    truncate_token_budget, wrap_untrusted,
};
use crate::waf::{
    BrowserIdentity, WafVendor, assess_response_with_content, parse_retry_after_secs,
};

const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_CONCURRENCY: usize = 4;
const MAX_HTTP_BODY_BYTES: usize = 32 * 1024 * 1024;
const MAX_LOCAL_FILE_BYTES: usize = 64 * 1024 * 1024;
const MAX_TOKEN_FILE_BYTES: u64 = 64 * 1024;
const MAX_REDIRECTS: usize = 5;
const PROXY_COOLDOWN: Duration = Duration::from_secs(60);
const HOST_POLITENESS: Duration = Duration::from_secs(1);
const EMBEDDED_PROBE_BUDGET: Duration = Duration::from_secs(2);
const INLINE_HTML_LIMIT: usize = 512 * 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoTier {
    #[default]
    Auto,
    Http,
    Browser,
    Headed,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputFormat {
    #[default]
    Md,
    Json,
    Text,
    Html,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SliceView {
    #[default]
    None,
    Outline,
    Section(String),
    Query(String),
    Tables,
    Links,
    Select(String),
}

fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}

fn default_method() -> String {
    "GET".to_string()
}

fn default_cache_policy() -> CachePolicy {
    CachePolicy::Default
}

fn default_public_only() -> bool {
    true
}

fn default_concurrency() -> usize {
    DEFAULT_CONCURRENCY
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AutoOpts {
    pub tier: AutoTier,
    pub format: OutputFormat,
    pub view: SliceView,
    pub keep_title: bool,
    pub max_chars: Option<usize>,
    pub token_budget: Option<usize>,
    pub wrap_untrusted: bool,
    pub fields: Vec<String>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    pub prefer_markdown: bool,
    pub wait_for: Option<String>,
    pub headers: Vec<(String, String)>,
    pub cookie: Option<String>,
    pub state_file: Option<PathBuf>,
    pub token_files: Vec<(String, PathBuf)>,
    #[serde(default = "default_method")]
    pub method: String,
    pub data: Option<String>,
    pub archive_fallback: bool,
    pub by_hand: bool,
    pub no_js: bool,
    pub no_daemon: bool,
    #[serde(default = "default_cache_policy")]
    pub cache_policy: CachePolicy,
    pub cache_dir: Option<PathBuf>,
    #[serde(default = "default_public_only")]
    pub public_only: bool,
    pub allow_private: bool,
    pub proxies: Vec<String>,
    #[serde(default = "default_concurrency")]
    pub concurrency: usize,
    pub checkpoint: Option<PathBuf>,
    pub chrome_path: Option<String>,
    pub is_batch: bool,
}

impl Default for AutoOpts {
    fn default() -> Self {
        Self {
            tier: AutoTier::Auto,
            format: OutputFormat::Md,
            view: SliceView::None,
            keep_title: false,
            max_chars: None,
            token_budget: None,
            wrap_untrusted: false,
            fields: Vec::new(),
            timeout_ms: DEFAULT_TIMEOUT_MS,
            prefer_markdown: false,
            wait_for: None,
            headers: Vec::new(),
            cookie: None,
            state_file: None,
            token_files: Vec::new(),
            method: default_method(),
            data: None,
            archive_fallback: false,
            by_hand: false,
            no_js: false,
            no_daemon: false,
            cache_policy: CachePolicy::Default,
            cache_dir: None,
            public_only: true,
            allow_private: false,
            proxies: Vec::new(),
            concurrency: DEFAULT_CONCURRENCY,
            checkpoint: None,
            chrome_path: None,
            is_batch: false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AutoReport {
    pub ok: bool,
    pub url: String,
    pub final_url: Option<String>,
    pub source: Option<String>,
    pub tier: Option<String>,
    pub status: Option<u16>,
    pub elapsed_ms: u64,
    pub title: String,
    pub markdown: String,
    pub text: Option<String>,
    pub html: Option<String>,
    pub negotiated_markdown: bool,
    pub truncated: bool,
    pub query_matched: Option<bool>,
    pub attempts: Vec<AttemptRecord>,
    pub error_kind: FailKind,
    pub error_message: Option<String>,
    pub waf_vendor: Option<String>,
    pub description: Option<String>,
    pub author: Option<String>,
    pub published_at: Option<String>,
    pub modified_at: Option<String>,
    pub canonical_url: Option<String>,
    pub language: Option<String>,
    pub site_name: Option<String>,
    pub page_type: Option<String>,
    pub links_count: Option<usize>,
    pub links: Option<Vec<String>>,
    pub tables: Option<Vec<ExtractedTable>>,
    pub outline: Option<Vec<HeadingEntry>>,
    pub retryable: bool,
    pub body_excerpt: Option<String>,
    pub archived_at: Option<String>,
    pub archive_url: Option<String>,
    pub search: Option<Value>,
    pub xxh64: Option<String>,
    pub simhash64: Option<String>,
    pub parse_us: Option<u64>,
}

impl AutoReport {
    /// Returns the process exit code (0–6) mapped from `error_kind`.
    pub fn exit_code(&self) -> i32 {
        exit_code(self.error_kind)
    }

    /// Converts the report to JSON, retaining `fields` plus control-flow keys.
    pub fn to_json_value(&self, fields: &[String]) -> Value {
        let mut val = serde_json::to_value(self).unwrap_or(Value::Null);
        if !fields.is_empty()
            && let Value::Object(ref mut map) = val
        {
            filter_json_fields(map, fields);
        }
        val
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct CachedMeta {
    tier: Option<String>,
    description: Option<String>,
    author: Option<String>,
    published_at: Option<String>,
    modified_at: Option<String>,
    canonical_url: Option<String>,
    language: Option<String>,
    site_name: Option<String>,
    page_type: Option<String>,
    xxh64: Option<String>,
    simhash64: Option<String>,
    negotiated_markdown: bool,
    links_count: Option<usize>,
}

fn has_control_chars(s: &str, allow_tab: bool) -> bool {
    s.bytes()
        .any(|b| b == 0x7f || (b < 0x20 && !(allow_tab && b == b'\t')))
}

fn is_forbidden_header(lower: &str) -> bool {
    matches!(
        lower,
        "host"
            | "content-length"
            | "transfer-encoding"
            | "connection"
            | "keep-alive"
            | "te"
            | "trailer"
            | "upgrade"
            | "expect"
            | "cookie"
            | "cookie2"
            | "set-cookie"
            | "accept-encoding"
            | "accept-charset"
            | "dnt"
    ) || lower.starts_with("proxy-")
        || lower.starts_with("sec-")
}

/// Validates a user-supplied HTTP header against forbidden names and control bytes.
pub fn validate_custom_header(name: &str, value: &str) -> Result<(), String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("header name cannot be empty".into());
    }
    if has_control_chars(name, false) || has_control_chars(value, true) {
        return Err(format!("header `{trimmed}` contains control characters"));
    }
    let lower = trimmed.to_ascii_lowercase();
    if is_forbidden_header(&lower) {
        return Err(format!("header `{trimmed}` is forbidden"));
    }
    HeaderName::from_bytes(trimmed.as_bytes())
        .map_err(|_| format!("invalid header name `{trimmed}`"))?;
    HeaderValue::from_str(value.trim())
        .map_err(|_| format!("invalid header value for `{trimmed}`"))?;
    Ok(())
}

/// Validates option combinations, headers, proxies, and token file permissions.
pub fn validate_auto_opts(opts: &AutoOpts) -> Result<(), String> {
    for (name, value) in &opts.headers {
        validate_custom_header(name, value)?;
    }
    if let Some(cookie) = &opts.cookie
        && has_control_chars(cookie, false)
    {
        return Err("cookie contains control characters".into());
    }
    let method = opts.method.trim().to_ascii_uppercase();
    if method != "GET" && method != "POST" {
        return Err(format!(
            "unsupported HTTP method `{}` (expected GET or POST)",
            opts.method
        ));
    }
    let effective_public = opts.public_only && !opts.allow_private;
    if effective_public && !opts.proxies.is_empty() {
        return Err(
            "--public-only cannot be combined with --proxy unless --allow-private is set".into(),
        );
    }
    for proxy in &opts.proxies {
        let parsed = Url::parse(proxy.trim()).map_err(|_| "invalid proxy URL".to_string())?;
        if !matches!(parsed.scheme(), "http" | "https" | "socks5" | "socks5h") {
            return Err("unsupported proxy scheme".into());
        }
    }
    if opts.cookie.is_some() && opts.state_file.is_some() {
        return Err("--cookie cannot be combined with --state-file".into());
    }
    if opts.tier == AutoTier::Http && opts.wait_for.is_some() {
        return Err("--tier http cannot be combined with --wait-for".into());
    }
    if opts.by_hand {
        if opts.is_batch {
            return Err("--by-hand is not supported in batch mode".into());
        }
        if opts.tier == AutoTier::Http {
            return Err("--by-hand cannot be combined with --tier http".into());
        }
        if opts.cache_policy == CachePolicy::CacheOnly {
            return Err("--by-hand cannot be combined with CacheOnly".into());
        }
    }
    for (host, path) in &opts.token_files {
        if host.trim().is_empty() {
            return Err("token-file host cannot be empty".into());
        }
        let _ = load_token_header(path)?;
    }
    Ok(())
}

/// Reads an owner-only token file as either `Header-Name: value` or `Authorization: Bearer`.
fn load_token_header(path: &Path) -> Result<(String, String), String> {
    // O_NOFOLLOW and fd metadata keep a swap of the path from redirecting the read.
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options
        .open(path)
        .map_err(|e| format!("token file {}: {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("token file {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "token file {} must be a regular non-symlink file",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (meta.mode() & 0o077) != 0 {
            return Err(format!(
                "token file {} must have owner-only permissions (mode & 0o077 == 0)",
                path.display()
            ));
        }
    }
    if meta.len() > MAX_TOKEN_FILE_BYTES {
        return Err(format!("token file {} is too large", path.display()));
    }
    let mut raw = String::with_capacity(meta.len() as usize);
    file.read_to_string(&mut raw)
        .map_err(|e| format!("token file {}: {e}", path.display()))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("token file {} is empty", path.display()));
    }
    if has_control_chars(trimmed, false) {
        return Err(format!(
            "token file {} contains control characters",
            path.display()
        ));
    }
    if let Some((name, val)) = trimmed.split_once(':') {
        let name = name.trim();
        let val = val.trim();
        validate_custom_header(name, val)?;
        Ok((name.to_string(), val.to_string()))
    } else {
        let val = format!("Bearer {trimmed}");
        HeaderValue::from_str(&val).map_err(|_| "invalid token value".to_string())?;
        Ok(("Authorization".to_string(), val))
    }
}

type ClientCell = std::sync::OnceLock<Result<reqwest::Client, String>>;

struct AutoContextInner {
    effective_public: bool,
    idle_per_host: usize,
    cache_dir: Option<PathBuf>,
    plain_client: ClientCell,
    http_client: ClientCell,
    proxy_clients: Vec<(String, ClientCell)>,
    proxy_cooldowns: Mutex<HashMap<String, tokio::time::Instant>>,
    cache: Option<std::sync::OnceLock<Option<Mutex<Cache>>>>,
    host_politeness: Mutex<HashMap<String, tokio::time::Instant>>,
    shared_chrome: Arc<tokio::sync::Mutex<Option<ChromeInstance>>>,
}

/// Reusable runtime context holding pooled HTTP clients, SQLite cache, and shared Chrome.
#[derive(Clone)]
pub struct AutoContext {
    local_fingerprints: bool,
    inner: Arc<AutoContextInner>,
}

impl AutoContext {
    /// Builds a shared execution context from `opts` with pooled HTTP/2 clients.
    pub fn new(opts: &AutoOpts) -> Result<Self, String> {
        let effective_public = opts.public_only && !opts.allow_private;
        let idle_per_host = opts.concurrency.max(8);
        let mut proxy_clients = Vec::with_capacity(opts.proxies.len());
        for proxy in &opts.proxies {
            let url = proxy.trim();
            reqwest::Proxy::all(url).map_err(|_| "invalid proxy configuration".to_string())?;
            proxy_clients.push((url.to_owned(), ClientCell::new()));
        }
        let cache = (opts.cache_policy != CachePolicy::Disabled).then(std::sync::OnceLock::new);
        Ok(Self {
            local_fingerprints: true,
            inner: Arc::new(AutoContextInner {
                effective_public,
                idle_per_host,
                cache_dir: opts.cache_dir.clone(),
                plain_client: ClientCell::new(),
                http_client: ClientCell::new(),
                proxy_clients,
                proxy_cooldowns: Mutex::new(HashMap::new()),
                cache,
                host_politeness: Mutex::new(HashMap::new()),
                shared_chrome: Arc::new(tokio::sync::Mutex::new(None)),
            }),
        })
    }

    /// Skips fingerprints for local files when only rendered content is needed.
    pub fn without_local_fingerprints(mut self) -> Self {
        self.local_fingerprints = false;
        self
    }

    /// Shuts down any lazily spawned shared browser instance.
    pub async fn shutdown(&self) {
        let mut guard = self.inner.shared_chrome.lock().await;
        if let Some(mut inst) = guard.take() {
            inst.shutdown().await;
        }
    }

    async fn wait_politeness(&self, host: &str) {
        if host.is_empty() || is_loopback_host(host) {
            return;
        }
        let key = host.to_ascii_lowercase();
        let wait_until = {
            let mut map = self
                .inner
                .host_politeness
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let now = tokio::time::Instant::now();
            let next = match map.get(&key) {
                Some(&prev) if prev + HOST_POLITENESS > now => prev + HOST_POLITENESS,
                _ => now,
            };
            map.insert(key, next);
            next
        };
        if wait_until > tokio::time::Instant::now() {
            tokio::time::sleep_until(wait_until).await;
        }
    }

    fn cache(&self) -> Option<&Mutex<Cache>> {
        self.inner
            .cache
            .as_ref()?
            .get_or_init(|| {
                Cache::open_default(self.inner.cache_dir.as_deref())
                    .ok()
                    .map(Mutex::new)
            })
            .as_ref()
    }

    fn client(&self, cell: &ClientCell, proxy: Option<&str>) -> Result<reqwest::Client, String> {
        cell.get_or_init(|| {
            build_http_client(
                self.inner.effective_public,
                proxy,
                self.inner.idle_per_host,
                true,
            )
        })
        .clone()
    }

    fn direct_client(&self) -> Result<reqwest::Client, String> {
        self.client(&self.inner.http_client, None)
    }

    fn client_for_hop(&self, url: &Url) -> Result<(Option<String>, reqwest::Client), String> {
        // Redirects are manual. Recheck the scheme before each connection.
        if url.scheme() == "http" && self.inner.proxy_clients.is_empty() {
            let client = self
                .inner
                .plain_client
                .get_or_init(|| {
                    build_http_client(
                        self.inner.effective_public,
                        None,
                        self.inner.idle_per_host,
                        false,
                    )
                })
                .clone()?;
            return Ok((None, client));
        }
        self.pick_client()
    }

    fn pick_client(&self) -> Result<(Option<String>, reqwest::Client), String> {
        if self.inner.proxy_clients.is_empty() {
            return Ok((None, self.direct_client()?));
        }
        let now = tokio::time::Instant::now();
        let cooldowns = self
            .inner
            .proxy_cooldowns
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (url, client) in &self.inner.proxy_clients {
            if cooldowns.get(url).is_none_or(|&until| until <= now) {
                drop(cooldowns);
                return Ok((Some(url.clone()), self.client(client, Some(url))?));
            }
        }
        // All proxies cooled down: pick the one closest to expiry.
        let best = self
            .inner
            .proxy_clients
            .iter()
            .min_by_key(|(url, _)| cooldowns.get(url).copied().unwrap_or(now))
            .expect("proxy_clients non-empty");
        drop(cooldowns);
        Ok((Some(best.0.clone()), self.client(&best.1, Some(&best.0))?))
    }

    fn mark_proxy_cooldown(&self, proxy_url: &str) {
        let mut cooldowns = self
            .inner
            .proxy_cooldowns
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cooldowns.insert(
            proxy_url.to_string(),
            tokio::time::Instant::now() + PROXY_COOLDOWN,
        );
    }
}

fn build_http_client(
    effective_public: bool,
    proxy_url: Option<&str>,
    idle_per_host: usize,
    load_native_roots: bool,
) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .tls_built_in_native_certs(load_native_roots)
        .redirect(Policy::none())
        .http2_adaptive_window(true)
        .tcp_nodelay(true)
        .pool_max_idle_per_host(idle_per_host)
        .tcp_keepalive(Some(Duration::from_secs(30)))
        .connect_timeout(Duration::from_secs(5));
    if let Some(proxy_url) = proxy_url {
        let proxy = reqwest::Proxy::all(proxy_url)
            .map_err(|_| "invalid proxy configuration".to_string())?;
        builder = builder.proxy(proxy);
    } else {
        builder = builder.no_proxy();
        if effective_public {
            builder = builder.dns_resolver(crate::net::public_dns_resolver());
        }
    }
    builder
        .build()
        .map_err(|e| format!("HTTP client init failed: {e}"))
}

fn is_loopback_host(host: &str) -> bool {
    let bare = host.trim().trim_start_matches('[').trim_end_matches(']');
    if bare.eq_ignore_ascii_case("localhost") || bare.to_ascii_lowercase().ends_with(".localhost") {
        return true;
    }
    bare.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn opt_nonempty(s: &str) -> Option<String> {
    let trimmed = s.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn page_type_str(pt: rc_native::PageType) -> &'static str {
    match pt {
        rc_native::PageType::Article => "article",
        rc_native::PageType::Documentation => "documentation",
        rc_native::PageType::Service => "service",
        rc_native::PageType::Forum => "forum",
        rc_native::PageType::Collection => "collection",
        rc_native::PageType::Listing => "listing",
        rc_native::PageType::Product => "product",
    }
}

fn waf_vendor_str(v: WafVendor) -> Option<String> {
    let s = match v {
        WafVendor::None => return None,
        WafVendor::Cloudflare => "cloudflare",
        WafVendor::DataDome => "datadome",
        WafVendor::Akamai => "akamai",
        WafVendor::PerimeterX => "perimeterx",
        WafVendor::Imperva => "imperva",
        WafVendor::AwsWaf => "aws_waf",
        WafVendor::Fastly => "fastly",
        WafVendor::Sucuri => "sucuri",
        WafVendor::Kasada => "kasada",
        WafVendor::Shape => "shape",
        WafVendor::QueueIt => "queue_it",
        WafVendor::GenericCaptcha => "generic_captcha",
        WafVendor::ConsentWall => "consent_wall",
        WafVendor::LoginWall => "login_wall",
        WafVendor::AccessWall => "access_wall",
    };
    Some(s.to_string())
}

fn fail_report(
    target: &str,
    started: Instant,
    kind: FailKind,
    msg: impl Into<String>,
    search_meta: Option<Value>,
) -> AutoReport {
    AutoReport {
        ok: false,
        url: target.to_string(),
        elapsed_ms: started.elapsed().as_millis() as u64,
        error_kind: kind,
        error_message: Some(msg.into()),
        retryable: is_retryable(kind),
        search: search_meta,
        ..Default::default()
    }
}

/// Runs the full 5-tier adaptive extraction pipeline for a single target URL or local file.
pub async fn run_auto_one(
    ctx: &AutoContext,
    target: &str,
    search_meta: Option<Value>,
    opts: &AutoOpts,
) -> AutoReport {
    let started = Instant::now();
    if let Err(err) = validate_auto_opts(opts) {
        return fail_report(target, started, FailKind::InvalidUrl, err, search_meta);
    }

    run_validated(ctx, target, search_meta, opts, Some(started), None).await
}

struct BatchStage {
    fetch: Arc<Semaphore>,
    /// Token files read once per batch, keyed by lowercased host.
    token_headers: Vec<(String, (String, String))>,
}

async fn run_validated(
    ctx: &AutoContext,
    target: &str,
    search_meta: Option<Value>,
    opts: &AutoOpts,
    started: Option<Instant>,
    stage: Option<&BatchStage>,
) -> AutoReport {
    let mut permit = match stage {
        Some(stage) => Some(stage.fetch.acquire().await.expect("open fetch semaphore")),
        None => None,
    };
    let started = started.unwrap_or_else(Instant::now);
    // 1. Local file path fast path.
    if !target.contains("://") && Path::new(target).is_file() {
        let mut report = run_local_file(target, opts, started, search_meta).await;
        finish_report(&mut report, opts, started, ctx.local_fingerprints);
        return report;
    }

    // 2. URL validation + SSRF check BEFORE cache lookup.
    let Ok(parsed_url) = Url::parse(target.trim()) else {
        return fail_report(
            target,
            started,
            FailKind::InvalidUrl,
            "invalid URL",
            search_meta,
        );
    };
    if !matches!(parsed_url.scheme(), "http" | "https") || parsed_url.host_str().is_none() {
        return fail_report(
            target,
            started,
            FailKind::InvalidUrl,
            "only http and https URLs are supported",
            search_meta,
        );
    }
    let effective_public = opts.public_only && !opts.allow_private;
    if effective_public && let Err(err) = validate_public_url(parsed_url.as_str()) {
        return fail_report(
            parsed_url.as_str(),
            started,
            FailKind::InvalidUrl,
            err.to_string(),
            search_meta,
        );
    }

    let url_str = parsed_url.as_str();
    let host = parsed_url.host_str().unwrap_or_default();
    let has_matching_token = opts
        .token_files
        .iter()
        .any(|(h, _)| h.eq_ignore_ascii_case(host));
    let method_is_get = opts.method.trim().eq_ignore_ascii_case("GET");
    let cache_eligible = opts.headers.is_empty()
        && opts.cookie.is_none()
        && opts.state_file.is_none()
        && opts.wait_for.is_none()
        && !matches!(opts.view, SliceView::Select(_) | SliceView::Links)
        && opts.format != OutputFormat::Html
        && method_is_get
        && !has_matching_token
        && opts.cache_policy != CachePolicy::Disabled;

    // 3. SQLite cache lookup.
    if cache_eligible
        && opts.cache_policy.reads()
        && let Some(max_age) = opts.cache_policy.max_age_secs()
        && let Some(cache_mutex) = ctx.cache()
    {
        let hit = {
            let guard = cache_mutex.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .get_page(url_str, effective_public, max_age)
                .ok()
                .flatten()
        };
        if let Some(cached) = hit {
            let mut report = report_from_cached(cached, opts, search_meta, started);
            finalize_report(&mut report, opts, started);
            return report;
        }
    }
    if opts.cache_policy == CachePolicy::CacheOnly {
        return fail_report(
            url_str,
            started,
            FailKind::NotFound,
            "cache_miss",
            search_meta,
        );
    }

    let mut report = AutoReport {
        url: url_str.to_owned(),
        search: search_meta,
        ..Default::default()
    };

    // 4. Learned public JSON API shortcut (cache enabled & tier == Auto).
    if cache_eligible
        && opts.tier == AutoTier::Auto
        && let Some(cache_mutex) = ctx.cache()
    {
        let shortcut = {
            let guard = cache_mutex.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .peek_api_shortcut(url_str, effective_public)
                .ok()
                .flatten()
        };
        if let Some(shortcut) = shortcut {
            if let Some(api_report) =
                try_api_shortcut(ctx, &shortcut, effective_public, opts, started).await
            {
                report = api_report;
                save_live_cache(ctx, &report, cache_eligible, effective_public, opts);
                finalize_report(&mut report, opts, started);
                return report;
            }
            let guard = cache_mutex.lock().unwrap_or_else(|e| e.into_inner());
            let _ = guard.delete_api_shortcut(url_str);
        }
    }

    // 5. Tier 1 — Public API Site Readers.
    let reader_eligible =
        matches!(opts.tier, AutoTier::Auto | AutoTier::Http) && cache_eligible && !opts.by_hand;
    if reader_eligible {
        match route_site(url_str) {
            SiteRoute::DirectRefuse { kind, reason } => {
                report.attempts.push(AttemptRecord {
                    tier: "api".into(),
                    identity: None,
                    status: 0,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    outcome: reason.into(),
                    error_kind: kind,
                    waf_vendor: None,
                });
                report.ok = false;
                report.tier = Some("api".into());
                report.error_kind = kind;
                report.error_message = Some(reason.into());
                finalize_report(&mut report, opts, started);
                return report;
            }
            SiteRoute::Reader(_) => {
                let t1 = Instant::now();
                let Ok(client) = ctx.direct_client() else {
                    return fail_report(
                        target,
                        started,
                        FailKind::NetworkError,
                        "HTTP client init failed",
                        report.search,
                    );
                };
                match read_site(&client, url_str, opts.timeout_ms).await {
                    Some(Ok(res)) => {
                        report.attempts.push(AttemptRecord {
                            tier: "api".into(),
                            identity: None,
                            status: 200,
                            elapsed_ms: t1.elapsed().as_millis() as u64,
                            outcome: res.source.into(),
                            error_kind: FailKind::None,
                            waf_vendor: None,
                        });
                        report.ok = true;
                        report.source = Some("live".into());
                        report.tier = Some("api".into());
                        report.status = Some(200);
                        report.final_url = Some(url_str.to_owned());
                        report.title = res.title;
                        report.author = opt_nonempty(&res.author);
                        report.published_at = opt_nonempty(&res.published);
                        report.markdown = if opts.format == OutputFormat::Text {
                            res.text.clone()
                        } else {
                            res.markdown
                        };
                        report.text = (opts.format == OutputFormat::Text).then_some(res.text);
                        if !res.links.is_empty() {
                            report.links_count = Some(res.links.len());
                            report.links = Some(res.links);
                        }
                        save_live_cache(ctx, &report, cache_eligible, effective_public, opts);
                        finalize_report(&mut report, opts, started);
                        return report;
                    }
                    Some(Err((kind, msg))) => {
                        report.attempts.push(AttemptRecord {
                            tier: "api".into(),
                            identity: None,
                            status: 0,
                            elapsed_ms: t1.elapsed().as_millis() as u64,
                            outcome: msg,
                            error_kind: kind,
                            waf_vendor: None,
                        });
                    }
                    None => {}
                }
            }
            SiteRoute::None => {}
        }
    }

    // 6. Tier 2 — HTTP + Identity Rotation + 429 Retry + Document/Embedded/Frameset.
    let skip_http = matches!(opts.tier, AutoTier::Browser | AutoTier::Headed)
        || opts.wait_for.is_some()
        || opts.by_hand;
    type JsPayload = (String, String, u16, Vec<(String, String)>);
    let mut tier2_html_for_js: Option<JsPayload> = None;
    let mut tier2_escalate = false;

    if !skip_http {
        let outcome = run_tier2_http(
            ctx,
            &parsed_url,
            effective_public,
            opts,
            &mut report,
            stage,
            &mut permit,
        )
        .await;
        match outcome {
            Tier2Outcome::Retry => unreachable!("identity retries are handled by tier 2"),
            Tier2Outcome::Done => {
                if report.ok {
                    save_live_cache(ctx, &report, cache_eligible, effective_public, opts);
                }
                finalize_report(&mut report, opts, started);
                return report;
            }
            Tier2Outcome::Escalate {
                raw_html,
                final_url,
                status,
                resp_headers,
                escalate_browser,
            } => {
                tier2_html_for_js = raw_html.map(|h| (h, final_url, status, resp_headers));
                tier2_escalate = escalate_browser;
            }
        }
    }

    // 7. Tier 3 — Embedded QuickJS-NG Sandbox.
    let mut need_browser = skip_http || (opts.tier == AutoTier::Auto && tier2_escalate);
    if opts.tier == AutoTier::Auto
        && !opts.no_js
        && rc_native::js_sandbox_available()
        && let Some((raw_html, final_url, status, resp_headers)) = tier2_html_for_js
        && matches!(report.error_kind, FailKind::Thin | FailKind::Empty)
    {
        match run_tier3_js(
            ctx,
            &raw_html,
            &final_url,
            status,
            &resp_headers,
            effective_public,
            opts,
            &mut report,
        )
        .await
        {
            Ok(escalate_more) => {
                if report.ok {
                    save_live_cache(ctx, &report, cache_eligible, effective_public, opts);
                    finalize_report(&mut report, opts, started);
                    return report;
                }
                need_browser = escalate_more;
            }
            Err(_) => {
                need_browser = true;
            }
        }
    }

    // 8. Tier 4 & 5 — Native Chrome CDP + Shared Daemon.
    if need_browser && opts.tier != AutoTier::Http {
        let initial_screen = if opts.by_hand {
            BrowserScreen::InteractiveWindow
        } else if opts.tier == AutoTier::Headed {
            BrowserScreen::HeadedUnseen
        } else {
            BrowserScreen::Headless
        };
        let ran = run_tier4_browser(
            ctx,
            &parsed_url,
            initial_screen,
            effective_public,
            cache_eligible,
            opts,
            &mut report,
        )
        .await;
        if !report.ok
            && ran
            && initial_screen == BrowserScreen::Headless
            && opts.tier == AutoTier::Auto
            && !opts.by_hand
            && report.error_kind == FailKind::Blocked
        {
            let _ = run_tier4_browser(
                ctx,
                &parsed_url,
                BrowserScreen::HeadedUnseen,
                effective_public,
                cache_eligible,
                opts,
                &mut report,
            )
            .await;
        }
        if report.ok {
            save_live_cache(ctx, &report, cache_eligible, effective_public, opts);
            finalize_report(&mut report, opts, started);
            return report;
        }
    }

    // 9. Archive & Paper Fallback.
    if !report.ok
        && opts.archive_fallback
        && matches!(
            report.error_kind,
            FailKind::NotFound
                | FailKind::NetworkError
                | FailKind::Timeout
                | FailKind::Blocked
                | FailKind::RateLimited
        )
        && let Ok(client) = ctx.direct_client()
        && let Some(arch) =
            fetch_archive_fallback(&client, url_str, opts.timeout_ms.min(12_000)).await
    {
        apply_archive_result(&mut report, arch, opts).await;
        finalize_report(&mut report, opts, started);
        return report;
    }

    finalize_report(&mut report, opts, started);
    report
}

/// Streams completed reports and checkpoints with bounded fetch and CPU stages.
pub async fn run_auto_batch<F>(
    ctx: &AutoContext,
    targets: Vec<(String, Option<Value>)>,
    opts: &AutoOpts,
    mut on_result: F,
) -> Result<(), String>
where
    F: FnMut(AutoReport),
{
    let mut batch_opts = opts.clone();
    batch_opts.is_batch = true;
    validate_auto_opts(&batch_opts)?;

    let done_urls = if let Some(ref cp_path) = batch_opts.checkpoint {
        load_checkpoint_urls(cp_path)?
    } else {
        HashSet::new()
    };

    let mut cp_file = if let Some(ref cp_path) = batch_opts.checkpoint {
        if let Some(parent) = cp_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("checkpoint dir {}: {e}", parent.display()))?;
        }
        Some(
            checkpoint_options()
                .create(true)
                .append(true)
                .open(cp_path)
                .map_err(|e| format!("checkpoint {}: {e}", cp_path.display()))?,
        )
    } else {
        None
    };

    let concurrency = batch_opts.concurrency.clamp(1, 16);
    // Owner-only token files are read once here instead of once per target.
    let token_headers = resolve_token_headers(&batch_opts.token_files);
    let mut set = JoinSet::new();
    let shared_opts = Arc::new(batch_opts);
    let mut pending = targets
        .into_iter()
        .filter(|(target, _)| !done_urls.contains(target));
    let stage = Arc::new(BatchStage {
        fetch: Arc::new(Semaphore::new(concurrency)),
        token_headers,
    });
    // Bound all active targets, overlapping HTTP I/O with inline extraction on Tokio workers.
    loop {
        while set.len() < concurrency + 2
            && let Some((target, meta)) = pending.next()
        {
            let ctx = ctx.clone();
            let opts = Arc::clone(&shared_opts);
            let stage = Arc::clone(&stage);
            set.spawn(async move {
                run_validated(&ctx, &target, meta, &opts, None, Some(&stage)).await
            });
        }

        let Some(result) = set.join_next().await else {
            return Ok(());
        };
        let report = result.map_err(|e| format!("batch task: {e}"))?;
        record_checkpoint(&mut cp_file, &report);
        on_result(report);
    }
}

/// Runs a batch across a fixed pool of persistent async workers, invoking `on_result`
/// directly on each worker so serialization stays cache-local and parallel.
pub async fn run_auto_batch_parallel<F>(
    ctx: &AutoContext,
    targets: Vec<(String, Option<Value>)>,
    opts: &AutoOpts,
    on_result: F,
) -> Result<(), String>
where
    F: Fn(AutoReport) + Send + Sync + 'static,
{
    let mut batch_opts = opts.clone();
    batch_opts.is_batch = true;
    validate_auto_opts(&batch_opts)?;

    let done_urls = if let Some(ref cp_path) = batch_opts.checkpoint {
        load_checkpoint_urls(cp_path)?
    } else {
        HashSet::new()
    };

    let cp_file = if let Some(ref cp_path) = batch_opts.checkpoint {
        if let Some(parent) = cp_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("checkpoint dir {}: {e}", parent.display()))?;
        }
        Some(Arc::new(Mutex::new(
            checkpoint_options()
                .create(true)
                .append(true)
                .open(cp_path)
                .map_err(|e| format!("checkpoint {}: {e}", cp_path.display()))?,
        )))
    } else {
        None
    };

    let pending: Vec<(String, Option<Value>)> = if done_urls.is_empty() {
        targets
    } else {
        targets
            .into_iter()
            .filter(|(target, _)| !done_urls.contains(target))
            .collect()
    };
    if pending.is_empty() {
        return Ok(());
    }

    let concurrency = batch_opts.concurrency.clamp(1, 16);
    let token_headers = resolve_token_headers(&batch_opts.token_files);
    let shared_opts = Arc::new(batch_opts);
    let stage = Arc::new(BatchStage {
        fetch: Arc::new(Semaphore::new(concurrency)),
        token_headers,
    });
    // Two spare workers overlap CPU extraction with the `concurrency` active HTTP fetches.
    let workers = (concurrency + 2).min(pending.len());
    let queue = Arc::new(Mutex::new(pending.into_iter()));
    let on_result = Arc::new(on_result);

    let mut set = JoinSet::new();
    for _ in 0..workers {
        let ctx = ctx.clone();
        let opts = Arc::clone(&shared_opts);
        let stage = Arc::clone(&stage);
        let queue = Arc::clone(&queue);
        let cp_file = cp_file.clone();
        let on_result = Arc::clone(&on_result);
        set.spawn(async move {
            loop {
                let next = {
                    let mut guard = queue.lock().unwrap_or_else(|e| e.into_inner());
                    guard.next()
                };
                let Some((target, meta)) = next else { break };
                let report = run_validated(&ctx, &target, meta, &opts, None, Some(&stage)).await;
                if let Some(ref cp) = cp_file {
                    let mut guard = cp.lock().unwrap_or_else(|e| e.into_inner());
                    record_checkpoint_file(&mut guard, &report);
                }
                on_result(report);
            }
        });
    }
    while let Some(res) = set.join_next().await {
        res.map_err(|e| format!("batch worker: {e}"))?;
    }
    Ok(())
}

fn record_checkpoint_file(f: &mut std::fs::File, report: &AutoReport) {
    if !report.ok && report.retryable {
        return;
    }
    let line = serde_json::json!({
        "url": report.url,
        "ok": report.ok,
        "error_kind": report.error_kind,
    });
    let _ = writeln!(f, "{line}");
    let _ = f.flush();
}

fn checkpoint_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW).mode(0o600);
    }
    options
}

fn load_checkpoint_urls(path: &Path) -> Result<HashSet<String>, String> {
    if !path.exists() {
        return Ok(HashSet::new());
    }
    let file = checkpoint_options()
        .read(true)
        .open(path)
        .map_err(|e| format!("checkpoint {}: {e}", path.display()))?;
    let reader = BufReader::new(file);
    let mut urls = HashSet::new();
    for line in reader.lines() {
        let line = line.map_err(|e| format!("checkpoint read: {e}"))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('{') {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed)
                && let Some(Value::String(u)) = map.get("url")
            {
                urls.insert(u.clone());
            }
        } else {
            urls.insert(trimmed.to_string());
        }
    }
    Ok(urls)
}

fn record_checkpoint(file: &mut Option<std::fs::File>, report: &AutoReport) {
    let Some(f) = file.as_mut() else {
        return;
    };
    if !report.ok && report.retryable {
        return;
    }
    let line = serde_json::json!({
        "url": report.url,
        "ok": report.ok,
        "error_kind": report.error_kind,
    });
    let _ = writeln!(f, "{line}");
    let _ = f.flush();
}

// ---------------------------------------------------------------------------
// Local File Extraction
// ---------------------------------------------------------------------------

async fn run_local_file(
    path_str: &str,
    opts: &AutoOpts,
    started: Instant,
    search_meta: Option<Value>,
) -> AutoReport {
    let path = Path::new(path_str);
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) => {
            return fail_report(
                path_str,
                started,
                FailKind::NotFound,
                e.to_string(),
                search_meta,
            );
        }
    };
    if meta.len() > MAX_LOCAL_FILE_BYTES as u64 {
        return fail_report(
            path_str,
            started,
            FailKind::UnsupportedType,
            "local file exceeds 64 MiB cap",
            search_meta,
        );
    }
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            return fail_report(
                path_str,
                started,
                FailKind::NotFound,
                e.to_string(),
                search_meta,
            );
        }
    };
    let mut report = AutoReport {
        url: path_str.to_string(),
        final_url: Some(path_str.to_string()),
        source: Some("local".into()),
        tier: Some("local".into()),
        search: search_meta,
        ..Default::default()
    };

    if is_pdf_bytes(&bytes, "", path_str) {
        match extract_pdf_native(&bytes) {
            Ok(out) => {
                report.ok = true;
                report.title = out.title;
                report.author = opt_nonempty(&out.author);
                report.markdown = if opts.format == OutputFormat::Text {
                    out.text.clone()
                } else {
                    out.markdown
                };
                report.text = (opts.format == OutputFormat::Text).then_some(out.text);
            }
            Err(
                PdfError::PasswordRequired
                | PdfError::ScannedOnly
                | PdfError::Corrupted(_)
                | PdfError::UnsupportedEncoding(_)
                | PdfError::TooLarge,
            ) => {
                let err = extract_pdf_native(&bytes).unwrap_err();
                report.ok = false;
                report.error_kind = FailKind::UnsupportedType;
                report.error_message = Some(err.to_string());
            }
        }
        return report;
    }

    if let Some(kind) = detect_office_kind(&bytes, "", path_str) {
        match extract_office(&bytes, kind) {
            Ok(out) => {
                report.ok = true;
                report.title = out.title;
                report.author = opt_nonempty(&out.author);
                report.markdown = if opts.format == OutputFormat::Text {
                    out.text.clone()
                } else {
                    out.markdown
                };
                report.text = (opts.format == OutputFormat::Text).then_some(out.text);
            }
            Err(e) => {
                report.ok = false;
                report.error_kind = FailKind::UnsupportedType;
                report.error_message = Some(e.to_string());
            }
        }
        return report;
    }

    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let decoded = match rc_native::vec_into_utf8(bytes) {
        Ok(s) => s,
        Err(raw) => {
            if matches!(ext.as_str(), "html" | "htm" | "xhtml") {
                decode_body(&raw, "text/html")
            } else {
                report.ok = false;
                report.error_kind = FailKind::UnsupportedType;
                report.error_message = Some("binary local file is not a supported format".into());
                return report;
            }
        }
    };

    if ext == "json" {
        if let Some(empty_reason) = empty_json_reason(&decoded) {
            report.ok = false;
            report.error_kind = FailKind::Empty;
            report.error_message = Some(empty_reason.into());
            return report;
        }
        let doc = render_text_document(path_str, "application/json", &decoded, MAX_HTTP_BODY_BYTES);
        report.ok = true;
        report.markdown = doc.content;
        report.text = (opts.format == OutputFormat::Text).then_some(decoded);
        return report;
    }

    let is_html = matches!(ext.as_str(), "html" | "htm" | "xhtml")
        || (!matches!(ext.as_str(), "md" | "markdown" | "txt" | "csv" | "tsv")
            && looks_like_html_prefix(&decoded));

    if is_html {
        let local_url = format!("file://{}", path.display());
        apply_html_extraction(&decoded, &local_url, opts, &mut report).await;
    } else {
        if decoded.trim().is_empty() {
            report.ok = false;
            report.error_kind = FailKind::Empty;
            report.error_message = Some("local file is empty".into());
        } else {
            report.ok = true;
            report.markdown = decoded.clone();
            report.text = (opts.format == OutputFormat::Text).then_some(decoded);
        }
    }
    report
}

fn looks_like_html_prefix(s: &str) -> bool {
    let prefix: String = s.chars().take(512).collect::<String>().to_ascii_lowercase();
    [
        "<!doctype html",
        "<html",
        "<head",
        "<body",
        "<main",
        "<article",
    ]
    .iter()
    .any(|m| prefix.contains(m))
}

// ---------------------------------------------------------------------------
// Cache Helpers & API Shortcut
// ---------------------------------------------------------------------------

fn report_from_cached(
    cached: CachedPage,
    opts: &AutoOpts,
    search_meta: Option<Value>,
    started: Instant,
) -> AutoReport {
    let meta: CachedMeta = serde_json::from_str(&cached.meta_json).unwrap_or_default();
    AutoReport {
        ok: true,
        url: cached.url,
        final_url: Some(cached.final_url),
        source: Some("cached".into()),
        tier: meta.tier,
        status: Some(cached.status),
        elapsed_ms: started.elapsed().as_millis() as u64,
        title: cached.title,
        text: (opts.format == OutputFormat::Text).then(|| cached.markdown.clone()),
        markdown: cached.markdown,
        negotiated_markdown: meta.negotiated_markdown,
        description: meta.description,
        author: meta.author,
        published_at: meta.published_at,
        modified_at: meta.modified_at,
        canonical_url: meta.canonical_url,
        language: meta.language,
        site_name: meta.site_name,
        page_type: meta.page_type,
        links_count: meta.links_count,
        xxh64: meta.xxh64,
        simhash64: meta.simhash64,
        search: search_meta,
        ..Default::default()
    }
}

fn save_live_cache(
    ctx: &AutoContext,
    report: &AutoReport,
    cache_eligible: bool,
    effective_public: bool,
    opts: &AutoOpts,
) {
    if !report.ok
        || !cache_eligible
        || !opts.cache_policy.writes()
        || report.source.as_deref() != Some("live")
    {
        return;
    }
    let Some(cache_mutex) = ctx.cache() else {
        return;
    };
    let meta = CachedMeta {
        tier: report.tier.clone(),
        description: report.description.clone(),
        author: report.author.clone(),
        published_at: report.published_at.clone(),
        modified_at: report.modified_at.clone(),
        canonical_url: report.canonical_url.clone(),
        language: report.language.clone(),
        site_name: report.site_name.clone(),
        page_type: report.page_type.clone(),
        xxh64: report.xxh64.clone(),
        simhash64: report.simhash64.clone(),
        negotiated_markdown: report.negotiated_markdown,
        links_count: report.links_count,
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let page = CachedPage {
        url: report.url.clone(),
        public_only: effective_public,
        status: report.status.unwrap_or(200),
        content_type: if report.negotiated_markdown {
            "text/markdown".into()
        } else {
            "text/html".into()
        },
        final_url: report
            .final_url
            .clone()
            .unwrap_or_else(|| report.url.clone()),
        title: report.title.clone(),
        markdown: report.markdown.clone(),
        meta_json: serde_json::to_string(&meta).unwrap_or_default(),
        fetched_at: now,
    };
    let guard = cache_mutex.lock().unwrap_or_else(|e| e.into_inner());
    let _ = guard.put_page(&page);
}

async fn try_api_shortcut(
    ctx: &AutoContext,
    shortcut: &crate::cache::ApiShortcut,
    effective_public: bool,
    opts: &AutoOpts,
    started: Instant,
) -> Option<AutoReport> {
    if effective_public && validate_public_url(&shortcut.api_url).is_err() {
        return None;
    }
    let parsed = Url::parse(&shortcut.api_url).ok()?;
    if let Some(host) = parsed.host_str() {
        ctx.wait_politeness(host).await;
    }
    let (_, client) = ctx.pick_client().ok()?;
    let timeout = Duration::from_millis(opts.timeout_ms.clamp(1000, 15_000));
    let resp = client
        .get(parsed)
        .header("Accept", "application/json")
        .timeout(timeout)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let status = resp.status().as_u16();
    let final_url = resp.url().to_string();
    let bytes = read_response_bytes(resp, MAX_HTTP_BODY_BYTES).await.ok()?;
    let body = String::from_utf8(bytes)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
    if empty_json_reason(&body).is_some() {
        return None;
    }
    let shingles = compute_shingles(&body);
    if shingle_containment(&shortcut.shingles, &shingles) < 0.35 {
        return None;
    }
    let doc = render_text_document(&final_url, "application/json", &body, MAX_HTTP_BODY_BYTES);
    Some(AutoReport {
        ok: true,
        url: shortcut.page_url.clone(),
        final_url: Some(final_url),
        source: Some("live".into()),
        tier: Some("api".into()),
        status: Some(status),
        elapsed_ms: started.elapsed().as_millis() as u64,
        markdown: doc.content,
        text: (opts.format == OutputFormat::Text).then_some(body),
        xxh64: Some(doc.xxh64),
        simhash64: Some(doc.simhash64),
        parse_us: Some(doc.parse_us),
        ..Default::default()
    })
}

// ---------------------------------------------------------------------------
// Tier 2 — HTTP + Identity Rotation + Embedded/Frameset
// ---------------------------------------------------------------------------

enum Tier2Outcome {
    Retry,
    Done,
    Escalate {
        raw_html: Option<String>,
        final_url: String,
        status: u16,
        resp_headers: Vec<(String, String)>,
        escalate_browser: bool,
    },
}

struct HttpPayload {
    final_url: String,
    status: u16,
    headers: Vec<(String, String)>,
    content_type: String,
    bytes: Vec<u8>,
}

enum HttpFetchErr {
    TimedOut(String),
    Network(String),
    InvalidRedirect(String),
    BlockedRedirect(String),
}

struct HttpAttempt {
    payload: HttpPayload,
    identity: BrowserIdentity,
    attempt_start: Instant,
    rotated: bool,
    can_retry: bool,
}

#[allow(clippy::too_many_arguments)]
async fn run_tier2_http<'a>(
    ctx: &AutoContext,
    initial_url: &Url,
    effective_public: bool,
    opts: &AutoOpts,
    report: &mut AutoReport,
    stage: Option<&'a BatchStage>,
    permit: &mut Option<SemaphorePermit<'a>>,
) -> Tier2Outcome {
    let host = initial_url.host_str().unwrap_or_default();
    let cached_identity = ctx.cache().and_then(|c| {
        let guard = c.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get_host_identity(host, effective_public)
            .ok()
            .flatten()
            .and_then(|s| BrowserIdentity::from_str_opt(&s))
    });
    let cached_waf_cookie = if opts.cookie.is_none() && opts.state_file.is_none() {
        ctx.cache().and_then(|c| {
            let guard = c.lock().unwrap_or_else(|e| e.into_inner());
            guard.get_waf_cookie(host, effective_public).ok().flatten()
        })
    } else {
        None
    };

    let state_cookie_header = opts
        .state_file
        .as_ref()
        .and_then(|p| load_storage_state(p).ok())
        .and_then(|s| cookie_header_for_url(&s, initial_url));

    let post_body = if opts.method.trim().eq_ignore_ascii_case("POST") {
        match resolve_post_body(opts.data.as_deref()) {
            Ok(b) => b,
            Err(e) => {
                report.ok = false;
                report.error_kind = FailKind::InvalidUrl;
                report.error_message = Some(e);
                return Tier2Outcome::Done;
            }
        }
    } else {
        None
    };

    let token_hdr = matching_token_header(initial_url, &opts.token_files, stage);
    let identities = BrowserIdentity::fallback_sequence(cached_identity);

    for (idx, identity) in identities.iter().enumerate() {
        let attempt_start = Instant::now();
        let extra_cookie = opts
            .cookie
            .as_deref()
            .or(state_cookie_header.as_deref())
            .or_else(|| cached_waf_cookie.as_ref().map(|w| w.cookie_header.as_str()));

        let fetch_res = fetch_http_with_retries(
            ctx,
            initial_url,
            *identity,
            effective_public,
            opts,
            extra_cookie,
            token_hdr.as_ref(),
            post_body.as_ref(),
        )
        .await;

        let payload = match fetch_res {
            Ok(p) => p,
            Err(HttpFetchErr::InvalidRedirect(msg)) => {
                let kind = FailKind::InvalidUrl;
                report.attempts.push(AttemptRecord {
                    tier: "http".into(),
                    identity: Some(identity.as_str().into()),
                    status: 0,
                    elapsed_ms: attempt_start.elapsed().as_millis() as u64,
                    outcome: msg.clone(),
                    error_kind: kind,
                    waf_vendor: None,
                });
                report.ok = false;
                report.tier = Some("http".into());
                report.error_kind = kind;
                report.error_message = Some(msg);
                return Tier2Outcome::Done;
            }
            Err(HttpFetchErr::BlockedRedirect(msg)) => {
                let kind = FailKind::Blocked;
                report.attempts.push(AttemptRecord {
                    tier: "http".into(),
                    identity: Some(identity.as_str().into()),
                    status: 0,
                    elapsed_ms: attempt_start.elapsed().as_millis() as u64,
                    outcome: msg.clone(),
                    error_kind: kind,
                    waf_vendor: None,
                });
                report.ok = false;
                report.tier = Some("http".into());
                report.error_kind = kind;
                report.error_message = Some(msg);
                return Tier2Outcome::Done;
            }
            Err(HttpFetchErr::TimedOut(msg)) => {
                report.attempts.push(AttemptRecord {
                    tier: "http".into(),
                    identity: Some(identity.as_str().into()),
                    status: 0,
                    elapsed_ms: attempt_start.elapsed().as_millis() as u64,
                    outcome: msg.clone(),
                    error_kind: FailKind::Timeout,
                    waf_vendor: None,
                });
                report.ok = false;
                report.tier = Some("http".into());
                report.error_kind = FailKind::Timeout;
                report.error_message = Some(msg);
                return Tier2Outcome::Done;
            }
            Err(HttpFetchErr::Network(msg)) => {
                report.attempts.push(AttemptRecord {
                    tier: "http".into(),
                    identity: Some(identity.as_str().into()),
                    status: 0,
                    elapsed_ms: attempt_start.elapsed().as_millis() as u64,
                    outcome: msg.clone(),
                    error_kind: FailKind::NetworkError,
                    waf_vendor: None,
                });
                report.ok = false;
                report.tier = Some("http".into());
                report.error_kind = FailKind::NetworkError;
                report.error_message = Some(msg);
                return Tier2Outcome::Done;
            }
        };

        let attempt = HttpAttempt {
            payload,
            identity: *identity,
            attempt_start,
            rotated: idx > 0,
            can_retry: idx + 1 < identities.len(),
        };
        let outcome = if let Some(stage) = stage {
            // Release the fetch slot before extraction so another request can overlap.
            drop(permit.take());
            let outcome =
                process_http_payload(ctx, opts, report, attempt, Some(&stage.fetch)).await;
            if matches!(outcome, Tier2Outcome::Retry) {
                *permit = Some(stage.fetch.acquire().await.expect("open fetch semaphore"));
            }
            outcome
        } else {
            process_http_payload(ctx, opts, report, attempt, None).await
        };
        if !matches!(outcome, Tier2Outcome::Retry) {
            return outcome;
        }
    }
    Tier2Outcome::Done
}

async fn process_http_payload(
    ctx: &AutoContext,
    opts: &AutoOpts,
    report: &mut AutoReport,
    attempt: HttpAttempt,
    fetch: Option<&Semaphore>,
) -> Tier2Outcome {
    let HttpAttempt {
        payload,
        identity,
        attempt_start,
        rotated,
        can_retry,
    } = attempt;
    let effective_public = opts.public_only && !opts.allow_private;
    let status = payload.status;
    let final_url = payload.final_url;
    let ct = payload.content_type;
    let headers = payload.headers;
    let bytes = payload.bytes;
    let media = ct.split(';').next().unwrap_or("").trim();
    let lower;
    let media = if media.bytes().any(|b| b.is_ascii_uppercase()) {
        lower = media.to_ascii_lowercase();
        lower.as_str()
    } else {
        media
    };

    // Non-HTML binary formats: PDF & Office.
    if is_pdf_bytes(&bytes, &ct, &final_url) {
        return handle_pdf_payload(
            bytes,
            &final_url,
            status,
            identity,
            attempt_start,
            opts,
            report,
        );
    }
    if let Some(kind) = detect_office_kind(&bytes, &ct, &final_url) {
        return handle_office_payload(
            bytes,
            kind,
            &final_url,
            status,
            identity,
            attempt_start,
            opts,
            report,
        );
    }

    let body_text = decode_http_bytes(bytes, &ct);

    if media == "text/markdown" {
        report.negotiated_markdown = true;
        report.ok = !body_text.trim().is_empty();
        report.source = Some("live".into());
        report.tier = Some("http".into());
        report.status = Some(status);
        report.final_url = Some(final_url);
        report.text = (opts.format == OutputFormat::Text).then(|| body_text.clone());
        report.markdown = body_text;
        report.error_kind = if report.ok {
            FailKind::None
        } else {
            FailKind::Empty
        };
        report.attempts.push(AttemptRecord {
            tier: "http".into(),
            identity: Some(identity.as_str().into()),
            status,
            elapsed_ms: attempt_start.elapsed().as_millis() as u64,
            outcome: if report.ok { "markdown" } else { "empty" }.into(),
            error_kind: report.error_kind,
            waf_vendor: None,
        });
        return Tier2Outcome::Done;
    }

    if media == "application/json" || media.ends_with("+json") {
        let empty_reason = empty_json_reason(&body_text);
        let doc = render_text_document(&final_url, &ct, &body_text, MAX_HTTP_BODY_BYTES);
        let j = judge_extraction(&JudgeInput {
            url: &final_url,
            status,
            headers: &headers,
            raw_body: &body_text,
            markdown: if empty_reason.is_some() {
                ""
            } else {
                &doc.content
            },
            title: "",
            visible_chars: body_text.chars().count(),
            visible_weight: body_text.chars().count(),
            is_remnant: false,
            is_whole: true,
            repeated_words: 0,
            script_count: 0,
            used_data: false,
            tier: "http",
            js_clean: false,
            browser_verified_same: false,
        });
        report.ok = j.ok && empty_reason.is_none();
        report.source = report.ok.then(|| "live".into());
        report.tier = Some("http".into());
        report.status = Some(status);
        report.final_url = Some(final_url);
        report.error_kind = if empty_reason.is_some() {
            FailKind::Empty
        } else {
            j.kind
        };
        report.error_message =
            (!report.ok).then(|| empty_reason.map(str::to_string).unwrap_or(j.reason));
        report.body_excerpt = (!report.ok && !j.body_excerpt.is_empty()).then_some(j.body_excerpt);
        if report.ok {
            report.markdown = doc.content;
            report.text = (opts.format == OutputFormat::Text).then_some(body_text);
            report.xxh64 = Some(doc.xxh64);
            report.simhash64 = Some(doc.simhash64);
            report.parse_us = Some(doc.parse_us);
        }
        report.attempts.push(AttemptRecord {
            tier: "http".into(),
            identity: Some(identity.as_str().into()),
            status,
            elapsed_ms: attempt_start.elapsed().as_millis() as u64,
            outcome: if report.ok { "json" } else { "json_error" }.into(),
            error_kind: report.error_kind,
            waf_vendor: None,
        });
        return Tier2Outcome::Done;
    }

    // Plain non-HTML text (e.g. text/plain, text/csv, XML).
    let is_html = media.is_empty()
        || media.contains("html")
        || media == "application/xhtml+xml"
        || looks_like_html_prefix(&body_text);
    if !is_html {
        let doc = render_text_document(&final_url, &ct, &body_text, MAX_HTTP_BODY_BYTES);
        let j = judge_extraction(&JudgeInput {
            url: &final_url,
            status,
            headers: &headers,
            raw_body: &body_text,
            markdown: &doc.content,
            title: "",
            visible_chars: doc.content.chars().count(),
            visible_weight: doc.content.chars().count(),
            is_remnant: false,
            is_whole: true,
            repeated_words: 0,
            script_count: 0,
            used_data: false,
            tier: "http",
            js_clean: false,
            browser_verified_same: false,
        });
        report.ok = j.ok;
        report.source = j.ok.then(|| "live".into());
        report.tier = Some("http".into());
        report.status = Some(status);
        report.final_url = Some(final_url);
        report.error_kind = j.kind;
        report.error_message = (!j.ok).then_some(j.reason);
        report.body_excerpt = (!j.ok && !j.body_excerpt.is_empty()).then_some(j.body_excerpt);
        if j.ok {
            report.markdown = doc.content;
            report.text = (opts.format == OutputFormat::Text).then_some(body_text);
            report.xxh64 = Some(doc.xxh64);
            report.simhash64 = Some(doc.simhash64);
            report.parse_us = Some(doc.parse_us);
        }
        report.attempts.push(AttemptRecord {
            tier: "http".into(),
            identity: Some(identity.as_str().into()),
            status,
            elapsed_ms: attempt_start.elapsed().as_millis() as u64,
            outcome: if j.ok { "text" } else { "text_fail" }.into(),
            error_kind: j.kind,
            waf_vendor: None,
        });
        return Tier2Outcome::Done;
    }

    // HTML extraction + sparse/embedded fallback + WAF + Judge.
    let mut used_data = false;
    let (body_text, mut distilled) = distill_http_html(
        body_text,
        rc_native::DistillOpts {
            skip_links: !matches!(opts.view, SliceView::Links),
            url: final_url.clone(),
            plain_text: opts.format == OutputFormat::Text,
            keep_title: opts.keep_title,
            keep_all: false,
            max_bytes: 0,
        },
        fetch.is_some(),
    )
    .await;

    let mut waf = assess_response_with_content(
        &final_url,
        status,
        &headers,
        &body_text,
        distilled.as_ref().map_or("", |d| d.parsed.title.as_str()),
        distilled.as_ref().map_or(0, |d| d.visible_weight),
    );

    // Check YouTube HTML extractor first when on YouTube hosts.
    if waf.vendor == WafVendor::None
        && (200..300).contains(&status)
        && !matches!(opts.view, SliceView::Select(_))
        && is_youtube_host(&final_url)
        && let Some(yt) = extract_youtube_from_html(&body_text, &final_url)
    {
        report.ok = true;
        report.source = Some("live".into());
        report.tier = Some("http".into());
        report.status = Some(status);
        report.final_url = Some(final_url);
        report.title = yt.title;
        report.author = opt_nonempty(&yt.author);
        report.published_at = opt_nonempty(&yt.published);
        report.markdown = if opts.format == OutputFormat::Text {
            yt.text.clone()
        } else {
            yt.markdown
        };
        report.text = (opts.format == OutputFormat::Text).then_some(yt.text);
        if !yt.links.is_empty() {
            report.links_count = Some(yt.links.len());
            report.links = Some(yt.links);
        }
        report.attempts.push(AttemptRecord {
            tier: "http".into(),
            identity: Some(identity.as_str().into()),
            status,
            elapsed_ms: attempt_start.elapsed().as_millis() as u64,
            outcome: "youtube_html".into(),
            error_kind: FailKind::None,
            waf_vendor: None,
        });
        return Tier2Outcome::Done;
    }

    // Sparse HTML recovery (JSON-LD, RSC, Next/Nuxt state, framesets, framework data/feeds)
    // when not hard-blocked and not using CSS selector mode.
    if waf.vendor == WafVendor::None
        && (200..300).contains(&status)
        && !matches!(opts.view, SliceView::Select(_))
        && let Ok(ref cur) = distilled
        && cur.visible_weight < 500
        && (cur.defect != rc_native::DistillDefect::None
            || cur.visible_chars < 400
            || cur.parsed.looks_like_spa())
        && let Some(better) = try_embedded_and_frames_recovery(
            ctx,
            &body_text,
            &final_url,
            cur,
            effective_public,
            opts,
            fetch,
        )
        .await
    {
        waf = assess_response_with_content(
            &final_url,
            status,
            &headers,
            &body_text,
            &better.parsed.title,
            better.visible_weight,
        );
        distilled = Ok(better);
        used_data = true;
    }

    // CSS selector path: evaluate after WAF/status check so 403/blocks report Blocked.
    if let SliceView::Select(ref selector) = opts.view {
        let preliminary_kind = if waf.is_login_wall {
            Some(FailKind::LoginRequired)
        } else if waf.vendor != WafVendor::None || matches!(status, 403 | 405 | 406 | 423 | 451) {
            Some(FailKind::Blocked)
        } else if status == 404 || status == 410 {
            Some(FailKind::NotFound)
        } else if status == 429 {
            Some(FailKind::RateLimited)
        } else {
            None
        };
        if preliminary_kind.is_none() && (200..300).contains(&status) {
            match select_html_fast(
                &body_text,
                selector,
                &final_url,
                opts.format == OutputFormat::Text,
            )
            .await
            {
                Ok(Some(selected)) if !selected.trim().is_empty() => {
                    report.ok = true;
                    report.source = Some("live".into());
                    report.tier = Some("http".into());
                    report.status = Some(status);
                    report.final_url = Some(final_url);
                    report.title = distilled
                        .as_ref()
                        .map_or_else(|_| String::new(), |d| d.parsed.title.clone());
                    report.markdown = selected.clone();
                    report.text = (opts.format == OutputFormat::Text).then_some(selected);
                    report.html = (opts.format == OutputFormat::Html).then_some(body_text);
                    report.attempts.push(AttemptRecord {
                        tier: "http".into(),
                        identity: Some(identity.as_str().into()),
                        status,
                        elapsed_ms: attempt_start.elapsed().as_millis() as u64,
                        outcome: "select".into(),
                        error_kind: FailKind::None,
                        waf_vendor: None,
                    });
                    return Tier2Outcome::Done;
                }
                Ok(_) | Err(_) => {
                    report.ok = false;
                    report.tier = Some("http".into());
                    report.status = Some(status);
                    report.final_url = Some(final_url);
                    report.error_kind = FailKind::SelectNoMatch;
                    report.error_message =
                        Some(format!("Selector `{selector}` matched no elements"));
                    report.attempts.push(AttemptRecord {
                        tier: "http".into(),
                        identity: Some(identity.as_str().into()),
                        status,
                        elapsed_ms: attempt_start.elapsed().as_millis() as u64,
                        outcome: "select_no_match".into(),
                        error_kind: FailKind::SelectNoMatch,
                        waf_vendor: None,
                    });
                    return Tier2Outcome::Done;
                }
            }
        }
    }

    let distilled_val = match distilled {
        Ok(d) => d,
        Err(msg) => {
            report.ok = false;
            report.tier = Some("http".into());
            report.status = Some(status);
            report.final_url = Some(final_url);
            report.error_kind = FailKind::UnsupportedType;
            report.error_message = Some(msg.into());
            return Tier2Outcome::Done;
        }
    };

    let browser_verified_same = (distilled_val.visible_chars < 350
        || distilled_val.visible_weight < 72)
        && ctx.cache().is_some_and(|cache| {
            let hash = format!(
                "{:016x}",
                rc_native::xxh64(distilled_val.parsed.markdown.as_bytes(), 0)
            );
            let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .is_short_body(&report.url, &hash, effective_public)
                .unwrap_or(false)
        });

    let j = judge_html_extraction(
        &JudgeInput {
            url: &final_url,
            status,
            headers: &headers,
            raw_body: &body_text,
            markdown: &distilled_val.parsed.markdown,
            title: &distilled_val.parsed.title,
            visible_chars: distilled_val.visible_chars,
            visible_weight: distilled_val.visible_weight,
            is_remnant: distilled_val.is_remnant,
            is_whole: distilled_val.is_whole,
            repeated_words: distilled_val.repeated_words,
            script_count: distilled_val.parsed.script_count,
            used_data,
            tier: "http",
            js_clean: false,
            browser_verified_same,
        },
        waf,
    );

    let waf_str = waf_vendor_str(waf.vendor);
    report.attempts.push(AttemptRecord {
        tier: "http".into(),
        identity: Some(identity.as_str().into()),
        status,
        elapsed_ms: attempt_start.elapsed().as_millis() as u64,
        outcome: j.reason.clone(),
        error_kind: j.kind,
        waf_vendor: waf_str.clone(),
    });

    let mut body_text = body_text;
    populate_report_from_distilled(
        report,
        distilled_val,
        &final_url,
        status,
        "http",
        opts,
        (opts.format == OutputFormat::Html).then(|| {
            if j.ok {
                std::mem::take(&mut body_text)
            } else {
                body_text.clone()
            }
        }),
    );
    report.waf_vendor = waf_str;

    if j.ok {
        report.ok = true;
        report.source = Some("live".into());
        report.error_kind = FailKind::None;
        report.error_message = None;
        if rotated
            && let Ok(url) = Url::parse(&report.url)
            && let Some(cache_mutex) = ctx.cache()
        {
            let guard = cache_mutex.lock().unwrap_or_else(|e| e.into_inner());
            let _ = guard.put_host_identity(
                url.host_str().unwrap_or_default(),
                identity.as_str(),
                effective_public,
            );
        }
        return Tier2Outcome::Done;
    }

    report.ok = false;
    report.error_kind = j.kind;
    report.error_message = Some(j.reason);
    report.body_excerpt = (!j.body_excerpt.is_empty()).then_some(j.body_excerpt);

    // Retry next identity only when blocked/403 and identities remain.
    if (j.kind == FailKind::Blocked || status == 403) && can_retry {
        return Tier2Outcome::Retry;
    }

    let escalate_browser = j.escalate || waf.is_challenge;
    Tier2Outcome::Escalate {
        raw_html: Some(body_text),
        final_url,
        status,
        resp_headers: headers,
        escalate_browser,
    }
}

#[allow(clippy::too_many_arguments)]
async fn fetch_http_with_retries(
    ctx: &AutoContext,
    initial_url: &Url,
    identity: BrowserIdentity,
    effective_public: bool,
    opts: &AutoOpts,
    extra_cookie: Option<&str>,
    token_hdr: Option<&(String, String)>,
    post_body: Option<&(String, Vec<u8>)>,
) -> Result<HttpPayload, HttpFetchErr> {
    let total_budget = Duration::from_millis(opts.timeout_ms.max(500));
    let deadline = tokio::time::Instant::now() + total_budget;
    let mut retries_429 = 0usize;
    let retry_429_fallbacks = [1u64, 4u64];

    'retry_429: loop {
        let mut current = initial_url.clone();
        let mut method_post = post_body.is_some();
        let mut hops = 0usize;

        'redirects: loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(HttpFetchErr::TimedOut("request timed out".into()));
            }
            if let Some(host) = current.host_str() {
                ctx.wait_politeness(host).await;
            }
            let (proxy_used, client) = ctx
                .client_for_hop(&current)
                .map_err(HttpFetchErr::Network)?;
            let req = build_http_request(
                &client,
                &current,
                initial_url,
                identity,
                opts,
                extra_cookie,
                token_hdr,
                if method_post { post_body } else { None },
                remaining,
            );

            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) => {
                    if let Some(ref proxy) = proxy_used
                        && (e.is_connect() || e.is_timeout())
                    {
                        ctx.mark_proxy_cooldown(proxy);
                        if ctx.inner.proxy_clients.len() > 1 {
                            continue 'redirects;
                        }
                    }
                    if e.is_timeout() {
                        return Err(HttpFetchErr::TimedOut(transport_error_text(e)));
                    }
                    return Err(HttpFetchErr::Network(transport_error_text(e)));
                }
            };

            let status = resp.status().as_u16();
            if status == 407
                && let Some(ref proxy) = proxy_used
            {
                ctx.mark_proxy_cooldown(proxy);
                if ctx.inner.proxy_clients.len() > 1 {
                    continue 'redirects;
                }
            }

            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                if hops >= MAX_REDIRECTS {
                    return Err(HttpFetchErr::InvalidRedirect("too many redirects".into()));
                }
                let Some(loc) = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                else {
                    break 'redirects;
                };
                let next = current.join(loc).map_err(|_| {
                    HttpFetchErr::InvalidRedirect("invalid redirect Location".into())
                })?;
                if !matches!(next.scheme(), "http" | "https") {
                    return Err(HttpFetchErr::InvalidRedirect(
                        "non-HTTP redirect target".into(),
                    ));
                }
                if effective_public && validate_public_url(next.as_str()).is_err() {
                    return Err(HttpFetchErr::BlockedRedirect(
                        "redirect target blocked by public-only SSRF policy".into(),
                    ));
                }
                if matches!(status, 301..=303) || next.origin() != initial_url.origin() {
                    method_post = false;
                }
                current = next;
                hops += 1;
                continue 'redirects;
            }

            let headers: Vec<(String, String)> = resp
                .headers()
                .iter()
                .filter_map(|(k, v)| Some((k.to_string(), v.to_str().ok()?.to_string())))
                .collect();

            if status == 429 && retries_429 < 2 {
                let wait_secs =
                    parse_retry_after_secs(&headers).unwrap_or(retry_429_fallbacks[retries_429]);
                let sleep_dur = Duration::from_secs(wait_secs);
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if sleep_dur < remaining {
                    retries_429 += 1;
                    tokio::time::sleep(sleep_dur).await;
                    continue 'retry_429;
                }
            }

            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let final_url = String::from(current);
            let bytes = match read_response_bytes(resp, MAX_HTTP_BODY_BYTES).await {
                Ok(b) => b,
                Err(e) => return Err(HttpFetchErr::Network(e)),
            };
            return Ok(HttpPayload {
                final_url,
                status,
                headers,
                content_type,
                bytes,
            });
        }

        return Err(HttpFetchErr::Network(
            "redirect loop terminated without response".into(),
        ));
    }
}

#[allow(clippy::too_many_arguments)]
fn build_http_request(
    client: &reqwest::Client,
    url: &Url,
    origin_url: &Url,
    identity: BrowserIdentity,
    opts: &AutoOpts,
    extra_cookie: Option<&str>,
    token_hdr: Option<&(String, String)>,
    post_body: Option<&(String, Vec<u8>)>,
    timeout: Duration,
) -> reqwest::RequestBuilder {
    let mut req = if post_body.is_some() {
        client.post(url.clone())
    } else {
        client.get(url.clone())
    };
    req = req.timeout(timeout);

    static CHROME: std::sync::OnceLock<HeaderMap> = std::sync::OnceLock::new();
    static FIREFOX: std::sync::OnceLock<HeaderMap> = std::sync::OnceLock::new();
    static SAFARI: std::sync::OnceLock<HeaderMap> = std::sync::OnceLock::new();
    let template = match identity {
        BrowserIdentity::Chrome => &CHROME,
        BrowserIdentity::Firefox => &FIREFOX,
        BrowserIdentity::SafariIos => &SAFARI,
    };
    // Only browser defaults are shared. Credentials stay request-local.
    let mut map = template
        .get_or_init(|| {
            let headers = identity.headers();
            let mut map = HeaderMap::with_capacity(headers.len());
            for (k, v) in headers {
                if let Ok(name) = HeaderName::from_bytes(k.as_bytes()) {
                    map.insert(name, HeaderValue::from_static(v));
                }
            }
            map
        })
        .clone();
    if opts.prefer_markdown {
        map.insert(
            reqwest::header::ACCEPT,
            HeaderValue::from_static(
                "text/markdown, text/html;q=0.9, application/xhtml+xml;q=0.8, */*;q=0.5",
            ),
        );
    }

    let same_origin = url.origin() == origin_url.origin();
    if same_origin
        && let Some(cookie) = extra_cookie
        && let Ok(val) = HeaderValue::from_str(cookie)
    {
        map.insert(reqwest::header::COOKIE, val);
    }

    // Never forward bearer/token credentials across hosts or over plaintext HTTP.
    if url.scheme() == "https"
        && same_origin
        && let Some((tk_name, tk_val)) = token_hdr
        && let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(tk_name.as_bytes()),
            HeaderValue::from_str(tk_val),
        )
    {
        map.insert(name, val);
    }

    if same_origin {
        for (k, v) in &opts.headers {
            if let (Ok(name), Ok(val)) = (
                HeaderName::from_bytes(k.trim().as_bytes()),
                HeaderValue::from_str(v.trim()),
            ) {
                map.insert(name, val);
            }
        }
    }
    if let Some((ct, body)) = post_body {
        if !map.contains_key(reqwest::header::CONTENT_TYPE)
            && let Ok(val) = HeaderValue::from_str(ct)
        {
            map.insert(reqwest::header::CONTENT_TYPE, val);
        }
        req = req.body(body.clone());
    }

    req.headers(map)
}

/// Returns the headers the browser tier may send: `--token-file` stays HTTP-only.
fn browser_extra_headers(opts: &AutoOpts) -> Vec<(String, String)> {
    opts.headers.clone()
}

/// Writes `bytes` to `path` through an exclusive, symlink-refusing temp sibling.
///
/// The temp name is unguessable and opened with `O_EXCL | O_NOFOLLOW`, so a
/// planted symlink cannot redirect the write; the rename then replaces `path`.
pub fn write_atomic_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;

    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let mut nonce = [0u8; 8];
    getrandom::fill(&mut nonce).map_err(|e| format!("temp name: {e}"))?;
    let suffix: String = nonce.iter().map(|byte| format!("{byte:02x}")).collect();
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("out");
    let temp = path.with_file_name(format!(".{name}.{suffix}.tmp"));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options
        .open(&temp)
        .map_err(|e| format!("write {}: {e}", temp.display()))?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(e) = written {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("write {}: {e}", temp.display()));
    }
    if let Err(e) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("rename {}: {e}", path.display()));
    }
    Ok(())
}

/// Reads every configured token file once, keyed by lowercased host.
fn resolve_token_headers(token_files: &[(String, PathBuf)]) -> Vec<(String, (String, String))> {
    token_files
        .iter()
        .filter_map(|(host, path)| {
            load_token_header(path)
                .ok()
                .map(|header| (host.to_ascii_lowercase(), header))
        })
        .collect()
}

fn matching_token_header(
    url: &Url,
    token_files: &[(String, PathBuf)],
    stage: Option<&BatchStage>,
) -> Option<(String, String)> {
    if url.scheme() != "https" {
        return None;
    }
    let host = url.host_str()?;
    if let Some(stage) = stage
        && let Some((name, value)) = stage
            .token_headers
            .iter()
            .find(|(scoped, _)| scoped.eq_ignore_ascii_case(host))
            .map(|(_, header)| header.clone())
    {
        return Some((name, value));
    }
    token_files
        .iter()
        .find(|(h, _)| h.eq_ignore_ascii_case(host))
        .and_then(|(_, path)| load_token_header(path).ok())
}

fn resolve_post_body(data: Option<&str>) -> Result<Option<(String, Vec<u8>)>, String> {
    let Some(raw) = data else {
        return Ok(None);
    };
    let bytes = if let Some(path) = raw.strip_prefix('@') {
        std::fs::read(path).map_err(|e| format!("post data file {path}: {e}"))?
    } else {
        raw.as_bytes().to_vec()
    };
    let trimmed = bytes.iter().copied().find(|b| !b.is_ascii_whitespace());
    let ct = if matches!(trimmed, Some(b'{' | b'[')) {
        "application/json"
    } else {
        "application/x-www-form-urlencoded"
    };
    Ok(Some((ct.to_string(), bytes)))
}

/// Renders a transport error without its URL, whose query string may hold secrets.
fn transport_error_text(err: reqwest::Error) -> String {
    err.without_url().to_string()
}

/// A hostile `Content-Length` must not reserve the whole body budget up front.
const MAX_BODY_PREALLOC: usize = 4 * 1024 * 1024;

fn body_prealloc(declared: Option<u64>, max_bytes: usize) -> usize {
    let cap = max_bytes.min(MAX_BODY_PREALLOC);
    declared.unwrap_or(0).min(cap as u64) as usize
}

/// Appends `chunk` up to `max_bytes`; returns whether all of it fit.
fn append_capped(out: &mut Vec<u8>, chunk: &[u8], max_bytes: usize) -> bool {
    let take = chunk.len().min(max_bytes - out.len());
    out.extend_from_slice(&chunk[..take]);
    take == chunk.len()
}

fn body_error(err: reqwest::Error) -> String {
    format!("body read failed: {}", transport_error_text(err))
}

async fn read_response_bytes(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let declared = resp.content_length();
    let Some(first) = resp.chunk().await.map_err(body_error)? else {
        return Ok(Vec::new());
    };
    let second = if first.len() <= max_bytes {
        resp.chunk().await.map_err(body_error)?
    } else {
        None
    };
    let Some(second) = second else {
        // Reuses the chunk's buffer when this is its only owner.
        let mut out = Vec::from(first);
        out.truncate(max_bytes);
        return Ok(out);
    };
    let mut out = Vec::with_capacity(body_prealloc(declared, max_bytes));
    let mut fits =
        append_capped(&mut out, &first, max_bytes) && append_capped(&mut out, &second, max_bytes);
    while fits && let Some(chunk) = resp.chunk().await.map_err(body_error)? {
        fits = append_capped(&mut out, &chunk, max_bytes);
    }
    Ok(out)
}

fn decode_http_bytes(bytes: Vec<u8>, content_type: &str) -> String {
    decode_body_owned(bytes, content_type)
}

fn empty_json_reason(body: &str) -> Option<&'static str> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Some("JSON response is empty");
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        let empty = match val {
            Value::Null => true,
            Value::String(s) => s.trim().is_empty(),
            Value::Array(a) => a.is_empty(),
            Value::Object(m) => m.is_empty(),
            _ => false,
        };
        if empty {
            return Some("JSON response has no content");
        }
    }
    None
}

fn handle_pdf_payload(
    bytes: Vec<u8>,
    final_url: &str,
    status: u16,
    identity: BrowserIdentity,
    attempt_start: Instant,
    opts: &AutoOpts,
    report: &mut AutoReport,
) -> Tier2Outcome {
    report.tier = Some("http".into());
    report.status = Some(status);
    report.final_url = Some(final_url.to_string());
    match extract_pdf_native(&bytes) {
        Ok(out) => {
            report.ok = true;
            report.source = Some("live".into());
            report.title = out.title;
            report.author = opt_nonempty(&out.author);
            report.markdown = if opts.format == OutputFormat::Text {
                out.text.clone()
            } else {
                out.markdown
            };
            report.text = (opts.format == OutputFormat::Text).then_some(out.text);
            report.error_kind = FailKind::None;
            report.attempts.push(AttemptRecord {
                tier: "http".into(),
                identity: Some(identity.as_str().into()),
                status,
                elapsed_ms: attempt_start.elapsed().as_millis() as u64,
                outcome: "pdf".into(),
                error_kind: FailKind::None,
                waf_vendor: None,
            });
        }
        Err(e) => {
            report.ok = false;
            report.error_kind = FailKind::UnsupportedType;
            report.error_message = Some(e.to_string());
            report.attempts.push(AttemptRecord {
                tier: "http".into(),
                identity: Some(identity.as_str().into()),
                status,
                elapsed_ms: attempt_start.elapsed().as_millis() as u64,
                outcome: e.to_string(),
                error_kind: FailKind::UnsupportedType,
                waf_vendor: None,
            });
        }
    }
    Tier2Outcome::Done
}

#[allow(clippy::too_many_arguments)]
fn handle_office_payload(
    bytes: Vec<u8>,
    kind: crate::office::OfficeKind,
    final_url: &str,
    status: u16,
    identity: BrowserIdentity,
    attempt_start: Instant,
    opts: &AutoOpts,
    report: &mut AutoReport,
) -> Tier2Outcome {
    report.tier = Some("http".into());
    report.status = Some(status);
    report.final_url = Some(final_url.to_string());
    match extract_office(&bytes, kind) {
        Ok(out) => {
            report.ok = true;
            report.source = Some("live".into());
            report.title = out.title;
            report.author = opt_nonempty(&out.author);
            report.markdown = if opts.format == OutputFormat::Text {
                out.text.clone()
            } else {
                out.markdown
            };
            report.text = (opts.format == OutputFormat::Text).then_some(out.text);
            report.error_kind = FailKind::None;
            report.attempts.push(AttemptRecord {
                tier: "http".into(),
                identity: Some(identity.as_str().into()),
                status,
                elapsed_ms: attempt_start.elapsed().as_millis() as u64,
                outcome: "office".into(),
                error_kind: FailKind::None,
                waf_vendor: None,
            });
        }
        Err(e) => {
            report.ok = false;
            report.error_kind = FailKind::UnsupportedType;
            report.error_message = Some(e.to_string());
            report.attempts.push(AttemptRecord {
                tier: "http".into(),
                identity: Some(identity.as_str().into()),
                status,
                elapsed_ms: attempt_start.elapsed().as_millis() as u64,
                outcome: e.to_string(),
                error_kind: FailKind::UnsupportedType,
                waf_vendor: None,
            });
        }
    }
    Tier2Outcome::Done
}

async fn try_embedded_and_frames_recovery(
    ctx: &AutoContext,
    raw_html: &str,
    final_url: &str,
    current: &rc_native::DistilledHtml,
    effective_public: bool,
    opts: &AutoOpts,
    fetch: Option<&Semaphore>,
) -> Option<rc_native::DistilledHtml> {
    let distill_opts = rc_native::DistillOpts {
        skip_links: !matches!(opts.view, SliceView::Links),
        url: final_url.to_string(),
        plain_text: opts.format == OutputFormat::Text,
        keep_title: opts.keep_title,
        keep_all: true,
        max_bytes: 0,
    };

    let embedded_candidates = [
        extract_json_ld_to_html(&current.parsed.json_ld, false),
        extract_rsc_flight_to_html(raw_html),
        extract_next_data_to_html(raw_html),
        extract_nuxt_or_state_to_html(raw_html),
    ];
    for emb in embedded_candidates.into_iter().flatten() {
        let html = if emb.title.is_empty() || emb.html.contains("<h1") {
            emb.html
        } else {
            embedded_heading(&emb.title, &emb.html)
        };
        if let Ok(cand) = distill_html_fast(&html, distill_opts.clone()).await
            && is_significantly_richer(cand.visible_chars, current.visible_chars)
        {
            return Some(cand);
        }
    }

    let deadline = tokio::time::Instant::now() + EMBEDDED_PROBE_BUDGET;

    // Expand up to 10 same-origin frames in <frameset> pages.
    let frame_urls = detect_frameset_urls(raw_html, final_url);
    if !frame_urls.is_empty()
        && let Ok(base) = Url::parse(final_url)
    {
        let mut combined_html = String::new();
        for frame_url in frame_urls.into_iter().take(10) {
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            let Ok(parsed_frame) = Url::parse(&frame_url) else {
                continue;
            };
            if parsed_frame.origin() != base.origin() {
                continue;
            }
            if effective_public && validate_public_url(parsed_frame.as_str()).is_err() {
                continue;
            }
            let _permit = match fetch {
                Some(limit) => Some(
                    tokio::time::timeout_at(deadline, limit.acquire())
                        .await
                        .ok()?
                        .ok()?,
                ),
                None => None,
            };
            let (_, client) = ctx.pick_client().ok()?;
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if let Ok(resp) = client.get(parsed_frame).timeout(rem).send().await
                && resp.status().is_success()
                && let Ok(bytes) = read_response_bytes(resp, 2 * 1024 * 1024).await
            {
                let frame_html = decode_http_bytes(bytes, "text/html");
                combined_html.push_str(&frame_html);
                combined_html.push('\n');
            }
        }
        if !combined_html.is_empty()
            && let Ok(cand) = distill_html_fast(&combined_html, distill_opts.clone()).await
            && is_significantly_richer(cand.visible_chars, current.visible_chars)
        {
            return Some(cand);
        }
    }

    // Probe discovered framework JSON endpoints and RSS/Atom feeds within the 2s budget.
    let mut probe_urls = discover_framework_data_urls(raw_html, final_url);
    for feed in &current.parsed.feeds {
        if !probe_urls.iter().any(|(_, u)| u == feed) {
            probe_urls.push(("feed", feed.clone()));
        }
    }
    if let Ok(base) = Url::parse(final_url) {
        for (kind, probe_url) in probe_urls {
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            let Ok(parsed_probe) = Url::parse(&probe_url) else {
                continue;
            };
            if parsed_probe.origin() != base.origin() {
                continue;
            }
            if effective_public && validate_public_url(parsed_probe.as_str()).is_err() {
                continue;
            }
            let _permit = match fetch {
                Some(limit) => Some(
                    tokio::time::timeout_at(deadline, limit.acquire())
                        .await
                        .ok()?
                        .ok()?,
                ),
                None => None,
            };
            let (_, client) = ctx.pick_client().ok()?;
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            let Ok(resp) = client.get(parsed_probe).timeout(rem).send().await else {
                continue;
            };
            if !resp.status().is_success() {
                continue;
            }
            let ct = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let Ok(bytes) = read_response_bytes(resp, 2 * 1024 * 1024).await else {
                continue;
            };
            let text = decode_http_bytes(bytes, &ct);
            let extracted = if matches!(kind, "rss" | "atom" | "feed") || ct.contains("xml") {
                extract_feed_to_html(&text)
            } else {
                let wrapped = format!(
                    r#"<script id="__NEXT_DATA__" type="application/json">{text}</script>"#
                );
                extract_next_data_to_html(&wrapped).or_else(|| {
                    let nuxt = format!(
                        r#"<script id="__NUXT_DATA__" type="application/json">{text}</script>"#
                    );
                    extract_nuxt_or_state_to_html(&nuxt)
                })
            };
            if let Some(emb) = extracted
                && let Ok(cand) = distill_html_fast(&emb.html, distill_opts.clone()).await
                && is_significantly_richer(cand.visible_chars, current.visible_chars)
            {
                return Some(cand);
            }
        }
    }

    None
}

fn is_significantly_richer(candidate_chars: usize, current_chars: usize) -> bool {
    if current_chars == 0 {
        candidate_chars > 0
    } else {
        candidate_chars.saturating_mul(2) > current_chars.saturating_mul(3)
    }
}

fn is_youtube_host(url: &str) -> bool {
    url.contains("youtube.com")
        && Url::parse(url).ok().is_some_and(|u| {
            matches!(
                u.host_str(),
                Some("www.youtube.com" | "youtube.com" | "m.youtube.com")
            )
        })
}

// ---------------------------------------------------------------------------
// Tier 3 — QuickJS-NG Sandbox
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
async fn run_tier3_js(
    ctx: &AutoContext,
    raw_html: &str,
    final_url: &str,
    status: u16,
    resp_headers: &[(String, String)],
    effective_public: bool,
    opts: &AutoOpts,
    report: &mut AutoReport,
) -> Result<bool, String> {
    let t0 = Instant::now();
    let html_owned = raw_html.to_string();
    let base_owned = final_url.to_string();
    let js_opts = rc_native::JsRunOpts::default();
    let (req_tx, mut req_rx) = tokio::sync::mpsc::channel::<(
        String,
        String,
        Option<Vec<u8>>,
        tokio::sync::oneshot::Sender<rc_native::JsFetchOutcome>,
    )>(8);

    let mut js_handle = tokio::task::spawn_blocking(move || {
        rc_native::run_js_sandbox(
            &html_owned,
            &base_owned,
            &js_opts,
            |method, sub_url, body| {
                let (tx, rx) = tokio::sync::oneshot::channel();
                if req_tx
                    .blocking_send((
                        method.to_string(),
                        sub_url.to_string(),
                        body.map(|b| b.to_vec()),
                        tx,
                    ))
                    .is_err()
                {
                    return rc_native::JsFetchOutcome::Error("sandbox channel closed".into());
                }
                rx.blocking_recv().unwrap_or_else(|_| {
                    rc_native::JsFetchOutcome::Error("subrequest dropped".into())
                })
            },
        )
    });

    let js_res = loop {
        tokio::select! {
            joined = &mut js_handle => {
                break joined.map_err(|e| format!("js sandbox panicked: {e}"))??;
            }
            Some((method, sub_url, sub_body, reply_tx)) = req_rx.recv() => {
                let outcome = execute_js_subrequest(
                    ctx,
                    final_url,
                    &method,
                    &sub_url,
                    sub_body.as_deref(),
                    effective_public,
                )
                .await;
                let _ = reply_tx.send(outcome);
            }
        }
    };

    // If scripts set cookies and triggered a same-URL reload/navigation, refetch once over HTTP.
    let js_rendered = js_res.rendered();
    let mut rendered_html = js_res.html;
    let mut effective_url = final_url.to_string();
    let mut effective_status = status;
    let mut effective_headers = resp_headers.to_vec();

    if !js_res.cookies.is_empty()
        && let Some(ref nav) = js_res.navigation
        && is_same_url_or_reload(final_url, nav)
        && let Ok(parsed_nav) = Url::parse(final_url)
    {
        let cookie_header = build_cookie_header_from_js(&js_res.cookies);
        if !cookie_header.is_empty()
            && let Ok(payload) = fetch_http_with_retries(
                ctx,
                &parsed_nav,
                BrowserIdentity::Chrome,
                effective_public,
                opts,
                Some(&cookie_header),
                None,
                None,
            )
            .await
        {
            effective_url = payload.final_url;
            effective_status = payload.status;
            effective_headers = payload.headers;
            rendered_html = decode_http_bytes(payload.bytes, &payload.content_type);
        }
    }

    if let SliceView::Select(ref selector) = opts.view {
        match select_html_fast(
            &rendered_html,
            selector,
            &effective_url,
            opts.format == OutputFormat::Text,
        )
        .await
        {
            Ok(Some(selected)) if !selected.trim().is_empty() => {
                report.ok = true;
                report.source = Some("live".into());
                report.tier = Some("js".into());
                report.status = Some(effective_status);
                report.final_url = Some(effective_url);
                report.markdown = selected.clone();
                report.text = (opts.format == OutputFormat::Text).then_some(selected);
                report.html = (opts.format == OutputFormat::Html).then_some(rendered_html);
                report.error_kind = FailKind::None;
                report.error_message = None;
                return Ok(false);
            }
            _ => {}
        }
    }

    let distilled = distill_html_fast(
        &rendered_html,
        rc_native::DistillOpts {
            skip_links: !matches!(opts.view, SliceView::Links),
            url: effective_url.clone(),
            plain_text: opts.format == OutputFormat::Text,
            keep_title: opts.keep_title,
            keep_all: false,
            max_bytes: 0,
        },
    )
    .await
    .map_err(|e| e.to_string())?;

    let waf = assess_response_with_content(
        &effective_url,
        effective_status,
        &effective_headers,
        &rendered_html,
        &distilled.parsed.title,
        distilled.visible_weight,
    );
    let js_clean = !js_res.has_fatal_exception;
    let j = judge_html_extraction(
        &JudgeInput {
            url: &effective_url,
            status: effective_status,
            headers: &effective_headers,
            raw_body: &rendered_html,
            markdown: &distilled.parsed.markdown,
            title: &distilled.parsed.title,
            visible_chars: distilled.visible_chars,
            visible_weight: distilled.visible_weight,
            is_remnant: distilled.is_remnant,
            is_whole: distilled.is_whole,
            repeated_words: distilled.repeated_words,
            script_count: distilled.parsed.script_count,
            used_data: js_res.subrequests > 0,
            tier: "js",
            js_clean,
            browser_verified_same: false,
        },
        waf,
    );

    let waf_str = waf_vendor_str(waf.vendor);
    report.attempts.push(AttemptRecord {
        tier: "js".into(),
        identity: None,
        status: effective_status,
        elapsed_ms: t0.elapsed().as_millis() as u64,
        outcome: j.reason.clone(),
        error_kind: j.kind,
        waf_vendor: waf_str.clone(),
    });

    if j.ok || js_rendered {
        populate_report_from_distilled(
            report,
            distilled,
            &effective_url,
            effective_status,
            "js",
            opts,
            if opts.format == OutputFormat::Html {
                Some(rendered_html)
            } else {
                None
            },
        );
        report.waf_vendor = waf_str;
    }

    if j.ok {
        report.ok = true;
        report.source = Some("live".into());
        report.error_kind = FailKind::None;
        report.error_message = None;
        Ok(false)
    } else {
        report.ok = false;
        report.error_kind = j.kind;
        report.error_message = Some(j.reason);
        report.body_excerpt = (!j.body_excerpt.is_empty()).then_some(j.body_excerpt);
        Ok(j.escalate || !js_clean || waf.is_challenge)
    }
}

fn embedded_heading(title: &str, html: &str) -> String {
    let escaped = title
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    format!("<h1>{escaped}</h1>\n{html}")
}

async fn execute_js_subrequest(
    ctx: &AutoContext,
    base_url: &str,
    method: &str,
    sub_url: &str,
    body: Option<&[u8]>,
    effective_public: bool,
) -> rc_native::JsFetchOutcome {
    let req_method = match (method, body) {
        ("GET", None) => reqwest::Method::GET,
        ("HEAD", None) => reqwest::Method::HEAD,
        _ => return rc_native::JsFetchOutcome::Skipped,
    };
    let Ok(base) = Url::parse(base_url) else {
        return rc_native::JsFetchOutcome::Error("invalid base URL".into());
    };
    let Ok(target) = base.join(sub_url) else {
        return rc_native::JsFetchOutcome::Error("invalid subrequest URL".into());
    };
    if !matches!(target.scheme(), "http" | "https") {
        return rc_native::JsFetchOutcome::Skipped;
    }
    if effective_public && validate_public_url(target.as_str()).is_err() {
        return rc_native::JsFetchOutcome::Skipped;
    }
    if let Some(host) = target.host_str() {
        ctx.wait_politeness(host).await;
    }
    let Ok((_, client)) = ctx.pick_client() else {
        return rc_native::JsFetchOutcome::Skipped;
    };
    let req = client
        .request(req_method, target.clone())
        .timeout(Duration::from_millis(2000));
    let Ok(resp) = req.send().await else {
        return rc_native::JsFetchOutcome::Error("subrequest failed".into());
    };
    let status = resp.status().as_u16();
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let final_url = resp.url().to_string();
    let Ok(bytes) = read_response_bytes(resp, 4 * 1024 * 1024).await else {
        return rc_native::JsFetchOutcome::Error("subrequest body read failed".into());
    };
    rc_native::JsFetchOutcome::Ok(rc_native::JsSubResponse {
        status,
        content_type,
        url: final_url,
        body: bytes,
    })
}

fn is_same_url_or_reload(base_url: &str, nav: &str) -> bool {
    let trimmed = nav.trim();
    if trimmed.eq_ignore_ascii_case("reload") || trimmed.is_empty() {
        return true;
    }
    let (Ok(mut base), Ok(base_ref)) = (Url::parse(base_url), Url::parse(base_url)) else {
        return false;
    };
    let Ok(mut target) = base_ref.join(trimmed) else {
        return false;
    };
    base.set_fragment(None);
    target.set_fragment(None);
    base == target
}

fn build_cookie_header_from_js(cookies: &[String]) -> String {
    cookies
        .iter()
        .filter_map(|line| {
            let pair = line.split(';').next()?.trim();
            pair.contains('=').then_some(pair)
        })
        .collect::<Vec<_>>()
        .join("; ")
}

// ---------------------------------------------------------------------------
// Tier 4 & 5 — Native Chrome CDP + Shared Daemon
// ---------------------------------------------------------------------------

async fn run_tier4_browser(
    ctx: &AutoContext,
    url: &Url,
    screen: BrowserScreen,
    effective_public: bool,
    cache_eligible: bool,
    opts: &AutoOpts,
    report: &mut AutoReport,
) -> bool {
    let t0 = Instant::now();
    let host = url.host_str().unwrap_or_default();
    let tier_name = if screen == BrowserScreen::Headless {
        "browser"
    } else {
        "headed"
    };

    let storage_state = match opts.state_file {
        Some(ref p) => match load_storage_state(p) {
            Ok(s) => Some(s),
            Err(e) => {
                report.error_kind = FailKind::InvalidUrl;
                report.error_message = Some(e);
                return false;
            }
        },
        None => None,
    };

    let cached_waf = if opts.cookie.is_none() && opts.state_file.is_none() {
        ctx.cache().and_then(|c| {
            let g = c.lock().unwrap_or_else(|e| e.into_inner());
            g.get_waf_cookie(host, effective_public).ok().flatten()
        })
    } else {
        None
    };

    let cdp_opts = CdpFetchOpts {
        url: url.to_string(),
        screen,
        timeout_ms: opts.timeout_ms,
        wait_for: opts.wait_for.clone(),
        extra_headers: browser_extra_headers(opts),
        extra_cookie: opts
            .cookie
            .clone()
            .or_else(|| cached_waf.map(|w| w.cookie_header)),
        storage_state,
        proxy: opts.proxies.first().cloned(),
        public_only: effective_public,
        by_hand: opts.by_hand,
        observe_apis: cache_eligible && opts.tier == AutoTier::Auto,
        chrome_path: opts.chrome_path.clone(),
    };

    let fetch_res: Result<CdpFetchResult, String> = if cfg!(target_os = "linux")
        && !opts.no_daemon
        && !opts.is_batch
        && screen == BrowserScreen::Headless
        && !opts.by_hand
    {
        fetch_via_daemon(&cdp_opts).await
    } else if opts.is_batch && screen == BrowserScreen::Headless {
        let mut guard = ctx.inner.shared_chrome.lock().await;
        let need_launch = match guard.as_mut() {
            Some(inst) => !inst.is_running(),
            None => true,
        };
        if need_launch {
            match ChromeInstance::launch_with_egress(
                opts.chrome_path.as_deref(),
                BrowserScreen::Headless,
                effective_public,
            )
            .await
            {
                Ok(inst) => *guard = Some(inst),
                Err(e) => {
                    record_browser_launch_failure(report, tier_name, t0, e);
                    return false;
                }
            }
        }
        guard
            .as_ref()
            .expect("chrome launched")
            .fetch(&cdp_opts)
            .await
    } else {
        match ChromeInstance::launch_with_egress(
            opts.chrome_path.as_deref(),
            screen,
            effective_public,
        )
        .await
        {
            Ok(mut inst) => {
                let res = inst.fetch(&cdp_opts).await;
                inst.shutdown().await;
                res
            }
            Err(e) => {
                record_browser_launch_failure(report, tier_name, t0, e);
                return false;
            }
        }
    };

    let cdp_res = match fetch_res {
        Ok(r) => r,
        Err(e) => {
            report.attempts.push(AttemptRecord {
                tier: tier_name.into(),
                identity: None,
                status: 0,
                elapsed_ms: t0.elapsed().as_millis() as u64,
                outcome: e.clone(),
                error_kind: FailKind::NetworkError,
                waf_vendor: None,
            });
            if report.error_kind == FailKind::None {
                report.error_kind = FailKind::NetworkError;
                report.error_message = Some(e);
            }
            return false;
        }
    };

    if let Some(ref state_path) = opts.state_file
        && let Some(ref exported) = cdp_res.exported_state
    {
        let _ = save_storage_state(state_path, exported);
    }

    if let SliceView::Select(ref selector) = opts.view {
        match select_html_fast(
            &cdp_res.html,
            selector,
            &cdp_res.final_url,
            opts.format == OutputFormat::Text,
        )
        .await
        {
            Ok(Some(selected)) if !selected.trim().is_empty() => {
                report.ok = true;
                report.source = Some("live".into());
                report.tier = Some(tier_name.into());
                report.status = Some(cdp_res.status);
                report.final_url = Some(cdp_res.final_url);
                report.markdown = selected.clone();
                report.text = (opts.format == OutputFormat::Text).then_some(selected);
                report.html = (opts.format == OutputFormat::Html).then_some(cdp_res.html);
                report.error_kind = FailKind::None;
                report.error_message = None;
                return true;
            }
            _ => {
                report.ok = false;
                report.tier = Some(tier_name.into());
                report.status = Some(cdp_res.status);
                report.final_url = Some(cdp_res.final_url);
                report.error_kind = FailKind::SelectNoMatch;
                report.error_message = Some(format!("Selector `{selector}` matched no elements"));
                return true;
            }
        }
    }

    let distilled = match distill_html_fast(
        &cdp_res.html,
        rc_native::DistillOpts {
            skip_links: !matches!(opts.view, SliceView::Links),
            url: cdp_res.final_url.clone(),
            plain_text: opts.format == OutputFormat::Text,
            keep_title: opts.keep_title,
            keep_all: false,
            max_bytes: 0,
        },
    )
    .await
    {
        Ok(d) => d,
        Err(e) => {
            report.ok = false;
            report.error_kind = FailKind::UnsupportedType;
            report.error_message = Some(e.into());
            return true;
        }
    };

    let waf = assess_response_with_content(
        &cdp_res.final_url,
        cdp_res.status,
        &[],
        &cdp_res.html,
        &distilled.parsed.title,
        distilled.visible_weight,
    );
    let j = judge_html_extraction(
        &JudgeInput {
            url: &cdp_res.final_url,
            status: cdp_res.status,
            headers: &[],
            raw_body: &cdp_res.html,
            markdown: &distilled.parsed.markdown,
            title: &distilled.parsed.title,
            visible_chars: distilled.visible_chars,
            visible_weight: distilled.visible_weight,
            is_remnant: distilled.is_remnant,
            is_whole: distilled.is_whole,
            repeated_words: distilled.repeated_words,
            script_count: distilled.parsed.script_count,
            used_data: false,
            tier: tier_name,
            js_clean: true,
            browser_verified_same: false,
        },
        waf,
    );

    let waf_str = waf_vendor_str(waf.vendor);
    report.attempts.push(AttemptRecord {
        tier: tier_name.into(),
        identity: None,
        status: cdp_res.status,
        elapsed_ms: t0.elapsed().as_millis() as u64,
        outcome: j.reason.clone(),
        error_kind: j.kind,
        waf_vendor: waf_str.clone(),
    });

    if j.ok {
        persist_browser_learnings(
            ctx,
            url,
            host,
            &cdp_res,
            &distilled,
            cache_eligible,
            effective_public,
        );
    }
    populate_report_from_distilled(
        report,
        distilled,
        &cdp_res.final_url,
        cdp_res.status,
        tier_name,
        opts,
        (opts.format == OutputFormat::Html).then_some(cdp_res.html),
    );
    report.waf_vendor = waf_str;
    report.ok = j.ok;
    report.error_kind = j.kind;
    if j.ok {
        report.source = Some("live".into());
        report.error_message = None;
    } else {
        report.error_message = Some(j.reason);
        report.body_excerpt = (!j.body_excerpt.is_empty()).then_some(j.body_excerpt);
    }
    true
}

fn record_browser_launch_failure(
    report: &mut AutoReport,
    tier_name: &str,
    t0: Instant,
    err: String,
) {
    report.attempts.push(AttemptRecord {
        tier: tier_name.into(),
        identity: None,
        status: 0,
        elapsed_ms: t0.elapsed().as_millis() as u64,
        outcome: err.clone(),
        error_kind: FailKind::NetworkError,
        waf_vendor: None,
    });
    if report.error_kind == FailKind::None {
        report.error_kind = FailKind::NetworkError;
        report.error_message = Some(err);
    }
}

fn persist_browser_learnings(
    ctx: &AutoContext,
    url: &Url,
    host: &str,
    cdp_res: &CdpFetchResult,
    distilled: &rc_native::DistilledHtml,
    cache_eligible: bool,
    effective_public: bool,
) {
    let Some(cache_mutex) = ctx.cache() else {
        return;
    };
    let guard = cache_mutex.lock().unwrap_or_else(|e| e.into_inner());
    if cache_eligible {
        if let Some(ref cookie) = cdp_res.clearance_cookie
            && cdp_res.clearance_ttl_secs > 0
        {
            let _ = guard.put_waf_cookie(
                host,
                cookie,
                &cdp_res.user_agent,
                cdp_res.clearance_ttl_secs,
                effective_public,
            );
        }
        let distilled_shingles = compute_shingles(&distilled.parsed.markdown);
        for obs in &cdp_res.observed_apis {
            if effective_public && validate_public_url(&obs.url).is_err() {
                continue;
            }
            if shingle_containment(&distilled_shingles, &obs.shingles) >= 0.5 {
                let min_chars = distilled.visible_chars.min(200);
                let _ = guard.put_api_shortcut(
                    url.as_str(),
                    &obs.url,
                    &obs.shingles,
                    min_chars,
                    effective_public,
                );
                break;
            }
        }
    }
    if distilled.visible_chars < 200 {
        let hash = format!(
            "{:016x}",
            rc_native::xxh64(distilled.parsed.markdown.as_bytes(), 0)
        );
        let _ = guard.put_short_body(url.as_str(), &hash, effective_public);
    }
}

// ---------------------------------------------------------------------------
// Archive Fallback & Shared Extraction / Slicing
// ---------------------------------------------------------------------------

async fn apply_archive_result(
    report: &mut AutoReport,
    arch: crate::archive::ArchiveResult,
    opts: &AutoOpts,
) {
    report.source = Some(arch.source.to_string());
    report.archived_at = arch.archived_at;
    report.archive_url = Some(arch.archive_url.clone());

    if let Some(ref pdf) = arch.pdf_bytes {
        match extract_pdf_native(pdf) {
            Ok(out) => {
                report.ok = true;
                report.title = if out.title.is_empty() {
                    arch.title
                } else {
                    out.title
                };
                report.author = opt_nonempty(&out.author);
                report.markdown = if opts.format == OutputFormat::Text {
                    out.text.clone()
                } else {
                    out.markdown
                };
                report.text = (opts.format == OutputFormat::Text).then_some(out.text);
                report.error_kind = FailKind::None;
                report.error_message = None;
            }
            Err(e) => {
                report.ok = false;
                report.error_kind = FailKind::UnsupportedType;
                report.error_message = Some(e.to_string());
            }
        }
        return;
    }

    if let Some(ref html) = arch.html {
        apply_html_extraction(html, &arch.archive_url, opts, report).await;
        if report.title.is_empty() {
            report.title = arch.title;
        }
        return;
    }

    report.ok = !arch.markdown.trim().is_empty();
    report.title = arch.title;
    report.markdown = arch.markdown;
    report.error_kind = if report.ok {
        FailKind::None
    } else {
        FailKind::Empty
    };
    if report.ok {
        report.error_message = None;
    }
}

async fn apply_html_extraction(
    html: &str,
    base_url: &str,
    opts: &AutoOpts,
    report: &mut AutoReport,
) {
    if let SliceView::Select(ref selector) = opts.view {
        match select_html_fast(html, selector, base_url, opts.format == OutputFormat::Text).await {
            Ok(Some(selected)) if !selected.trim().is_empty() => {
                report.ok = true;
                report.markdown = selected.clone();
                report.text = (opts.format == OutputFormat::Text).then_some(selected);
                report.html = (opts.format == OutputFormat::Html).then(|| html.to_string());
                report.error_kind = FailKind::None;
                report.error_message = None;
            }
            _ => {
                report.ok = false;
                report.error_kind = FailKind::SelectNoMatch;
                report.error_message = Some(format!("Selector `{selector}` matched no elements"));
            }
        }
        return;
    }

    match distill_html_fast(
        html,
        rc_native::DistillOpts {
            skip_links: !matches!(opts.view, SliceView::Links),
            url: base_url.to_string(),
            plain_text: opts.format == OutputFormat::Text,
            keep_title: opts.keep_title,
            keep_all: false,
            max_bytes: 0,
        },
    )
    .await
    {
        Ok(d) => {
            let tier = report.tier.clone().unwrap_or_else(|| "local".into());
            populate_report_from_distilled(
                report,
                d,
                base_url,
                report.status.unwrap_or(200),
                &tier,
                opts,
                if opts.format == OutputFormat::Html {
                    Some(html.to_string())
                } else {
                    None
                },
            );
            report.ok = !report.markdown.trim().is_empty();
            report.error_kind = if report.ok {
                FailKind::None
            } else {
                FailKind::Empty
            };
            if report.ok {
                report.error_message = None;
            } else {
                report.error_message = Some("No meaningful extracted content".into());
            }
        }
        Err(e) => {
            report.ok = false;
            report.error_kind = FailKind::UnsupportedType;
            report.error_message = Some(e.into());
        }
    }
}

fn populate_report_from_distilled(
    report: &mut AutoReport,
    d: rc_native::DistilledHtml,
    final_url: &str,
    status: u16,
    tier: &str,
    opts: &AutoOpts,
    raw_html: Option<String>,
) {
    let t0 = Instant::now();
    report.tier = Some(tier.to_string());
    report.status = Some(status);
    report.final_url = Some(final_url.to_string());
    report.title = d.parsed.title;
    report.markdown = d.parsed.markdown;
    report.text = (opts.format == OutputFormat::Text).then(|| report.markdown.clone());
    report.html = raw_html;
    report.truncated |= d.parsed.truncated;
    report.description = opt_nonempty(&d.parsed.description);
    report.author = opt_nonempty(&d.parsed.author);
    report.published_at = opt_nonempty(&d.parsed.published);
    report.modified_at = opt_nonempty(&d.parsed.modified);
    report.canonical_url = opt_nonempty(&d.parsed.canonical);
    report.language = opt_nonempty(&d.parsed.language);
    report.site_name = opt_nonempty(&d.parsed.site_name);
    report.page_type = Some(page_type_str(d.page_type).into());

    let keep_links = matches!(opts.view, SliceView::Links);
    if keep_links {
        let (links_count, links) =
            resolve_links(final_url, &d.parsed.base_href, &d.parsed.links, true);
        report.links_count = Some(links_count);
        report.links = Some(links);
    } else {
        report.links_count = Some(d.parsed.anchor_count as usize);
    }
    report.parse_us = Some(t0.elapsed().as_micros() as u64);
}

fn resolve_links(
    final_url: &str,
    base_href: &str,
    raw_links: &[(bool, String)],
    keep_links: bool,
) -> (usize, Vec<String>) {
    if raw_links.is_empty() {
        return (0, Vec::new());
    }
    let base = Url::parse(final_url).ok().and_then(|u| {
        if base_href.trim().is_empty() {
            Some(u)
        } else {
            u.join(base_href.trim()).ok().or(Some(u))
        }
    });
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (_, raw) in raw_links {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let resolved = match &base {
            Some(b) => match b.join(trimmed) {
                Ok(u) if matches!(u.scheme(), "http" | "https") => String::from(u),
                _ => continue,
            },
            None => trimmed.to_string(),
        };
        if keep_links {
            if seen.insert(resolved.clone()) {
                out.push(resolved);
            }
        } else {
            seen.insert(resolved);
        }
    }
    (seen.len(), out)
}

fn cookie_header_for_url(state: &StorageState, url: &Url) -> Option<String> {
    let host = url.host_str()?.to_ascii_lowercase();
    let path = url.path();
    let is_https = url.scheme() == "https";
    let pairs: Vec<String> = state
        .cookies
        .iter()
        .filter(|c| {
            if c.secure && !is_https {
                return false;
            }
            let domain = c.domain.trim_start_matches('.').to_ascii_lowercase();
            let host_match = host == domain || host.ends_with(&format!(".{domain}"));
            let path_match = c.path.is_empty() || path.starts_with(&c.path);
            host_match && path_match
        })
        .map(|c| format!("{}={}", c.name, c.value))
        .collect();
    (!pairs.is_empty()).then(|| pairs.join("; "))
}

async fn distill_http_html(
    html: String,
    opts: rc_native::DistillOpts,
    batch: bool,
) -> (String, Result<rc_native::DistilledHtml, &'static str>) {
    // Keep network workers available while larger batch pages are distilled.
    let limit = if batch { 16 * 1024 } else { INLINE_HTML_LIMIT };
    if html.len() <= limit {
        let distilled = rc_native::distill_html(&html, &opts);
        return (html, distilled);
    }

    tokio::task::spawn_blocking(move || {
        let distilled = rc_native::distill_html(&html, &opts);
        (html, distilled)
    })
    .await
    .unwrap_or_else(|_| (String::new(), Err("distill task panicked")))
}

async fn distill_html_fast(
    html: &str,
    opts: rc_native::DistillOpts,
) -> Result<rc_native::DistilledHtml, &'static str> {
    if html.len() <= INLINE_HTML_LIMIT {
        return rc_native::distill_html(html, &opts);
    }
    let html = html.to_owned();
    tokio::task::spawn_blocking(move || rc_native::distill_html(&html, &opts))
        .await
        .map_err(|_| "distill task panicked")?
}

async fn select_html_fast(
    html: &str,
    selector: &str,
    url: &str,
    plain_text: bool,
) -> Result<Option<String>, &'static str> {
    if html.len() <= INLINE_HTML_LIMIT {
        return rc_native::select_html(html, selector, url, plain_text, 0);
    }
    let (html, selector, url) = (html.to_owned(), selector.to_owned(), url.to_owned());
    tokio::task::spawn_blocking(move || {
        rc_native::select_html(&html, &selector, &url, plain_text, 0)
    })
    .await
    .map_err(|_| "select task panicked")?
}

fn finalize_report(report: &mut AutoReport, opts: &AutoOpts, started: Instant) {
    finish_report(report, opts, started, true);
}

fn finish_report(report: &mut AutoReport, opts: &AutoOpts, started: Instant, fingerprints: bool) {
    if report.ok {
        match &opts.view {
            SliceView::Outline => {
                let entries = build_outline(&report.markdown);
                report.markdown = format_outline(&entries);
                report.outline = Some(entries);
            }
            SliceView::Section(spec) => match extract_sections(&report.markdown, spec) {
                Some(sliced) => report.markdown = sliced,
                None => {
                    report.ok = false;
                    report.error_kind = FailKind::SectionNoMatch;
                    report.error_message = Some(format!("Section `{spec}` matched no headings"));
                }
            },
            SliceView::Query(q) => {
                let budget = opts.max_chars.unwrap_or(DEFAULT_QUERY_CHARS);
                match query_markdown(&report.markdown, q, budget) {
                    Some(matched) => {
                        report.markdown = matched;
                        report.query_matched = Some(true);
                    }
                    None => {
                        report.markdown.clear();
                        report.query_matched = Some(false);
                    }
                }
            }
            SliceView::Tables => {
                let tables = extract_tables(&report.markdown);
                if tables.is_empty() {
                    report.ok = false;
                    report.error_kind = FailKind::TablesNoMatch;
                    report.error_message = Some("No Markdown tables found".into());
                } else {
                    report.markdown = tables
                        .iter()
                        .map(|t| t.markdown.as_str())
                        .collect::<Vec<_>>()
                        .join("\n\n");
                    report.tables = Some(tables);
                }
            }
            SliceView::Links => {
                let joined = report
                    .links
                    .as_ref()
                    .map(|l| l.join("\n"))
                    .unwrap_or_default();
                report.markdown = joined;
            }
            SliceView::None | SliceView::Select(_) => {}
        }
    }

    if report.ok {
        if let Some(max_chars) = opts.max_chars
            && report.markdown.chars().count() > max_chars
        {
            report.markdown = truncate_chars(&report.markdown, max_chars);
            if let Some(ref mut t) = report.text {
                *t = truncate_chars(t, max_chars);
            }
            report.truncated = true;
        }
        if let Some(budget) = opts.token_budget {
            let cut = truncate_token_budget(&report.markdown, budget);
            if cut.len() < report.markdown.len() {
                report.truncated = true;
            }
            report.markdown = cut;
            if let Some(ref mut t) = report.text {
                *t = truncate_token_budget(t, budget);
            }
        }
        if opts.wrap_untrusted {
            report.markdown = wrap_untrusted(&report.markdown);
            if let Some(ref mut t) = report.text {
                *t = wrap_untrusted(t);
            }
            if let Some(ref mut h) = report.html {
                *h = wrap_untrusted(h);
            }
        }
        if opts.format == OutputFormat::Text && report.text.is_none() {
            report.text = Some(report.markdown.clone());
        }
        if opts.format != OutputFormat::Html {
            report.html = None;
        }
        if fingerprints && report.xxh64.is_none() {
            report.xxh64 = Some(format!(
                "{:016x}",
                rc_native::xxh64(report.markdown.as_bytes(), 0)
            ));
        }
        if fingerprints && !opts.is_batch && report.simhash64.is_none() {
            report.simhash64 = Some(format!(
                "{:016x}",
                rc_native::simhash64(report.markdown.as_bytes())
            ));
        }
    }

    report.retryable = is_retryable(report.error_kind);
    report.elapsed_ms = started.elapsed().as_millis() as u64;
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::http::{HeaderValue as AxumHeaderValue, StatusCode};
    use axum::response::Html;
    use axum::routing::get;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    #[test]
    fn batch_stage_serves_token_headers_without_rereading_disk() {
        let stage = BatchStage {
            fetch: Arc::new(Semaphore::new(1)),
            token_headers: vec![(
                "api.test".to_string(),
                ("Authorization".to_string(), "Bearer batch".to_string()),
            )],
        };
        let https = Url::parse("https://api.test/v1").expect("url");
        let missing = vec![("api.test".to_string(), PathBuf::from("/nonexistent/token"))];
        let want = Some(("Authorization".to_string(), "Bearer batch".to_string()));
        assert_eq!(
            matching_token_header(&https, &missing, Some(&stage)),
            want,
            "a batch resolves its token files once, not per target"
        );
        assert!(
            matching_token_header(&https, &missing, None).is_none(),
            "without the batch cache the missing file yields no header"
        );
        let plain = Url::parse("http://api.test/v1").expect("url");
        assert!(matching_token_header(&plain, &missing, Some(&stage)).is_none());
    }

    #[test]
    fn response_capacity_follows_content_length_up_to_a_ceiling() {
        let max = 32 * 1024 * 1024;
        assert_eq!(body_prealloc(None, max), 0);
        assert_eq!(body_prealloc(Some(2_000_000), max), 2_000_000);
        assert_eq!(body_prealloc(Some(u64::MAX), max), MAX_BODY_PREALLOC);
        assert_eq!(body_prealloc(Some(u64::MAX), 10), 10);
    }

    #[tokio::test]
    async fn response_bytes_respect_the_cap_across_chunk_layouts() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        for max in [0, 2, 3, 4, 6, 7, 100] {
            let single =
                reqwest::Response::from(axum::http::Response::new(reqwest::Body::from("abcdefg")));
            assert_eq!(
                read_response_bytes(single, max).await.unwrap(),
                b"abcdefg"[..max.min(7)]
            );

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let _ = socket.read(&mut [0; 1024]).await;
                for part in [
                    "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n",
                    "3\r\ndef\r\n",
                    "1\r\ng\r\n0\r\n\r\n",
                ] {
                    if socket.write_all(part.as_bytes()).await.is_err() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            });
            let resp = reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap()
                .get(format!("http://{addr}/"))
                .send()
                .await
                .unwrap();
            assert_eq!(
                read_response_bytes(resp, max).await.unwrap(),
                b"abcdefg"[..max.min(7)]
            );
            server.await.unwrap();
        }
    }

    #[test]
    fn http_decoding_matches_the_charset_decoder_and_moves_utf8() {
        let meta = |pad: usize, label: &str| {
            let mut body = format!("{}<meta charset={label}>", " ".repeat(pad)).into_bytes();
            body.extend_from_slice("é日本".as_bytes());
            body
        };
        let bodies = [
            meta(0, "utf-8"),
            meta(0, "shift_jis"),
            meta(990, "windows-1252"),
            meta(2000, "shift_jis"),
            meta(0, "iso-2022-kr"),
            b"\xef\xbb\xbf<p>x</p>".to_vec(),
            b"\xff\xfea\x00".to_vec(),
            "<p>日本語</p>".repeat(400).into_bytes(),
            b"\x93\xfa\x96{".to_vec(),
        ];
        for content_type in [
            "text/html",
            "text/plain",
            "text/html; charset=utf-8",
            "text/html; charset=shift_jis",
            "application/json",
            "",
        ] {
            for body in &bodies {
                assert_eq!(
                    decode_http_bytes(body.clone(), content_type),
                    decode_body(body, content_type),
                    "{content_type} {body:?}"
                );
            }
        }
        for body in [meta(0, "utf-8"), "日本語".repeat(1000).into_bytes()] {
            let address = body.as_ptr();
            let decoded = decode_http_bytes(body, "text/html");
            assert_eq!(decoded.as_ptr(), address);
        }
    }

    fn test_opts(temp_dir: &Path) -> AutoOpts {
        AutoOpts {
            public_only: false,
            allow_private: true,
            cache_dir: Some(temp_dir.to_path_buf()),
            no_daemon: true,
            ..Default::default()
        }
    }

    fn temp_dir(label: &str) -> PathBuf {
        let mut raw = [0u8; 6];
        let _ = getrandom::fill(&mut raw);
        let hex: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        let dir = std::env::temp_dir().join(format!("rc-pipeline-{label}-{hex}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn redirect_credentials_require_exact_origin() {
        let opts = AutoOpts {
            headers: vec![("X-Secret".into(), "custom".into())],
            ..Default::default()
        };
        let client = reqwest::Client::new();
        let origin = Url::parse("https://example.test/start").unwrap();
        for (next, allowed) in [
            ("https://example.test:443/ok", true),
            ("http://example.test/", false),
            ("https://example.test:8443/", false),
            ("https://other.test/", false),
        ] {
            let req = build_http_request(
                &client,
                &Url::parse(next).unwrap(),
                &origin,
                BrowserIdentity::Chrome,
                &opts,
                Some("session=private"),
                Some(&("Authorization".into(), "Bearer private".into())),
                None,
                Duration::from_secs(1),
            )
            .build()
            .unwrap();
            for key in ["cookie", "authorization", "x-secret"] {
                assert_eq!(req.headers().contains_key(key), allowed, "{key} on {next}");
            }
        }
    }

    #[tokio::test]
    async fn cross_port_redirect_drops_post_body() {
        let dir = temp_dir("redirect");
        let opts = test_opts(&dir);
        let ctx = AutoContext::new(&opts).unwrap();
        let dest = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let location = format!("http://{}/", dest.local_addr().unwrap());
        let app = Router::new().route(
            "/",
            get(|body: String| async move { format!("GET:{body}") }),
        );
        tokio::spawn(async move { axum::serve(dest, app).await.unwrap() });
        for status in [
            StatusCode::TEMPORARY_REDIRECT,
            StatusCode::PERMANENT_REDIRECT,
        ] {
            let src = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = Url::parse(&format!("http://{}/", src.local_addr().unwrap())).unwrap();
            let next = location.clone();
            let app = Router::new().route(
                "/",
                axum::routing::post(move || async move { (status, [("location", next)]) }),
            );
            tokio::spawn(async move { axum::serve(src, app).await.unwrap() });
            let Ok(result) = fetch_http_with_retries(
                &ctx,
                &url,
                BrowserIdentity::Chrome,
                false,
                &opts,
                None,
                None,
                Some(&("text/plain".into(), b"private".to_vec())),
            )
            .await
            else {
                panic!("redirect failed")
            };
            assert_eq!(result.bytes, b"GET:");
        }
    }

    #[tokio::test]
    async fn js_subrequests_reject_writes() {
        let ctx = AutoContext::new(&test_opts(&temp_dir("js-method"))).unwrap();
        for method in ["POST", "PUT", "DELETE", "PATCH"] {
            assert!(matches!(
                execute_js_subrequest(&ctx, "https://example.test/", method, "/", None, true).await,
                rc_native::JsFetchOutcome::Skipped
            ));
        }
    }

    #[test]
    fn embedded_title_is_text() {
        assert_eq!(
            embedded_heading("<img>&", "<p>body</p>"),
            "<h1>&lt;img&gt;&amp;</h1>\n<p>body</p>"
        );
    }

    fn build_synthetic_pdf(text: &str) -> Vec<u8> {
        let stream_data = format!("BT /F1 12 Tf 72 720 Td ({text}) Tj ET");
        let objs = [
            "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n".to_string(),
            "2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n".to_string(),
            "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>\nendobj\n".to_string(),
            format!(
                "4 0 obj\n<< /Length {} >>\nstream\n{}\nendstream\nendobj\n",
                stream_data.len(),
                stream_data
            ),
            "5 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n".to_string(),
        ];
        let mut pdf = Vec::from(b"%PDF-1.4\n".as_slice());
        let mut offsets = Vec::new();
        for obj in &objs {
            offsets.push(pdf.len());
            pdf.extend_from_slice(obj.as_bytes());
        }
        let xref_pos = pdf.len();
        pdf.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes(),
        );
        for off in &offsets {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n",
                objs.len() + 1
            )
            .as_bytes(),
        );
        pdf
    }

    fn build_minimal_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut central = Vec::new();
        for (name, data) in entries {
            let local_off = buf.len() as u32;
            let crc = crc32_simple(data);
            let name_bytes = name.as_bytes();
            let size = data.len() as u32;
            // Local file header (stored, method 0).
            buf.extend_from_slice(&0x04034b50u32.to_le_bytes());
            buf.extend_from_slice(&20u16.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            buf.extend_from_slice(&crc.to_le_bytes());
            buf.extend_from_slice(&size.to_le_bytes());
            buf.extend_from_slice(&size.to_le_bytes());
            buf.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            buf.extend_from_slice(name_bytes);
            buf.extend_from_slice(data);

            // Central directory header.
            central.extend_from_slice(&0x02014b50u32.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&size.to_le_bytes());
            central.extend_from_slice(&size.to_le_bytes());
            central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&local_off.to_le_bytes());
            central.extend_from_slice(name_bytes);
        }
        let cd_off = buf.len() as u32;
        let cd_len = central.len() as u32;
        buf.extend_from_slice(&central);
        buf.extend_from_slice(&0x06054b50u32.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        buf.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        buf.extend_from_slice(&cd_len.to_le_bytes());
        buf.extend_from_slice(&cd_off.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf
    }

    fn crc32_simple(data: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    fn build_synthetic_docx(heading: &str, body: &str) -> Vec<u8> {
        let doc_xml = format!(
            r#"<?xml version="1.0"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
<w:body>
<w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>{heading}</w:t></w:r></w:p>
<w:p><w:r><w:t>{body}</w:t></w:r></w:p>
</w:body>
</w:document>"#
        );
        build_minimal_zip(&[("word/document.xml", doc_xml.as_bytes())])
    }

    #[tokio::test]
    async fn local_file_extraction_handles_html_pdf_and_docx() {
        let dir = temp_dir("local");
        let html_path = dir.join("sample.html");
        let pdf_path = dir.join("sample.pdf");
        let docx_path = dir.join("sample.docx");

        std::fs::write(
            &html_path,
            "<html><head><title>Local Title</title></head><body><main><h1>Local Title</h1><p>Extracted cleanly from local disk.</p></main></body></html>",
        )
        .unwrap();
        std::fs::write(&pdf_path, build_synthetic_pdf("Hello Synthetic PDF")).unwrap();
        std::fs::write(
            &docx_path,
            build_synthetic_docx("Docx Heading", "Docx Body Paragraph"),
        )
        .unwrap();

        let opts = test_opts(&dir);
        let ctx = AutoContext::new(&opts).unwrap();

        let r_html = run_auto_one(&ctx, html_path.to_str().unwrap(), None, &opts).await;
        assert!(r_html.ok, "{r_html:?}");
        assert_eq!(r_html.source.as_deref(), Some("local"));
        assert_eq!(r_html.tier.as_deref(), Some("local"));
        assert!(
            r_html
                .markdown
                .contains("Extracted cleanly from local disk.")
        );

        let r_pdf = run_auto_one(&ctx, pdf_path.to_str().unwrap(), None, &opts).await;
        assert!(r_pdf.ok, "{r_pdf:?}");
        assert_eq!(r_pdf.source.as_deref(), Some("local"));
        assert!(r_pdf.markdown.contains("Hello Synthetic PDF"));

        let r_docx = run_auto_one(&ctx, docx_path.to_str().unwrap(), None, &opts).await;
        assert!(r_docx.ok, "{r_docx:?}");
        assert_eq!(r_docx.source.as_deref(), Some("local"));
        assert!(r_docx.markdown.contains("Docx Heading"));
        assert!(r_docx.markdown.contains("Docx Body Paragraph"));
        assert!(ctx.inner.plain_client.get().is_none());
        assert!(ctx.inner.http_client.get().is_none());
        assert!(ctx.inner.cache.as_ref().unwrap().get().is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn batch_throughput_completion_order_and_checkpoint_resume() {
        let dir = temp_dir("batch");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());

        let app = Router::new()
            .route(
                "/slow",
                get(|| async {
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    Html("<main><h1>Slow</h1><p>Completed second despite starting first with enough prose text to pass judge cleanly.</p></main>")
                }),
            )
            .route(
                "/fast",
                get(|| async {
                    Html("<main><h1>Fast</h1><p>Completed first immediately with enough prose text to pass judge cleanly.</p></main>")
                }),
            )
            .route(
                "/ok3",
                get(|| async {
                    Html("<main><h1>Third</h1><p>Third page with enough prose text to pass judge cleanly without browser fallback.</p></main>")
                }),
            )
            .route(
                "/fail404",
                get(|| async { (StatusCode::NOT_FOUND, Html("<h1>404 Not Found</h1>")) }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cp_path = dir.join("batch.ckpt");
        let mut opts = test_opts(&dir);
        opts.concurrency = 4;
        opts.checkpoint = Some(cp_path.clone());
        let ctx = AutoContext::new(&opts).unwrap();

        let targets = vec![
            (format!("{base}/slow"), Some(serde_json::json!({"rank": 1}))),
            (format!("{base}/fast"), Some(serde_json::json!({"rank": 2}))),
            (format!("{base}/fail404"), None),
        ];

        let mut order = Vec::new();
        run_auto_batch(&ctx, targets, &opts, |r| {
            order.push((r.url.clone(), r.ok, r.exit_code(), r.search.clone()));
        })
        .await
        .unwrap();

        assert_eq!(order.len(), 3);
        let fast_pos = order
            .iter()
            .position(|(u, ..)| u.ends_with("/fast"))
            .unwrap();
        let slow_pos = order
            .iter()
            .position(|(u, ..)| u.ends_with("/slow"))
            .unwrap();
        assert!(
            fast_pos < slow_pos,
            "expected /fast to complete before /slow: {order:?}"
        );
        assert!(
            order
                .iter()
                .any(|(u, ok, code, _)| u.ends_with("/fail404") && !ok && *code == 1)
        );

        // Resume with checkpoint: /slow, /fast, /fail404 must be skipped, only /ok3 runs.
        let targets2 = vec![
            (format!("{base}/slow"), None),
            (format!("{base}/fast"), None),
            (format!("{base}/fail404"), None),
            (format!("{base}/ok3"), None),
        ];
        let mut resumed = Vec::new();
        run_auto_batch(&ctx, targets2, &opts, |r| resumed.push(r))
            .await
            .unwrap();
        assert_eq!(resumed.len(), 1);
        assert!(resumed[0].url.ends_with("/ok3"));
        assert!(resumed[0].ok);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn batch_reuses_workers_after_identity_retries() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().route("/", get(|headers: HeaderMap| async move {
            if headers["user-agent"].to_str().unwrap().contains("Chrome/") {
                return (StatusCode::FORBIDDEN, Html("<h1>Access denied</h1>"));
            }
            (StatusCode::OK, Html("<main><p>The town library will open its new reading room next week after a year of renovation work.</p></main>"))
        }));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let opts = AutoOpts {
            tier: AutoTier::Http,
            concurrency: 1,
            public_only: false,
            cache_policy: CachePolicy::Disabled,
            ..AutoOpts::default()
        };
        let ctx = AutoContext::new(&opts).unwrap();
        let targets = (0..5)
            .map(|i| (url.clone(), Some(Value::from(i))))
            .collect();
        let mut seen = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(5),
            run_auto_batch(&ctx, targets, &opts, |report| {
                assert!(report.ok, "{report:?}");
                assert_eq!(report.attempts.len(), 2);
                seen.push(report.search.unwrap().as_u64().unwrap());
            }),
        )
        .await
        .unwrap()
        .unwrap();
        seen.sort_unstable();
        assert_eq!(seen, [0, 1, 2, 3, 4]);
    }

    #[tokio::test]
    async fn rich_http_batch_articles_with_passive_scripts_succeed_on_first_request() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let prose =
            "The council approved the library renovation after a public hearing. ".repeat(45);
        let html = format!(
            "<html><head><title>Library renovation</title><script src='/cdn-cgi/challenge-platform/metrics.js'></script><script src='/_incapsula_resource'></script></head><body><article><p>{prose}</p></article></body></html>"
        );
        let app = Router::new().route("/", get(move || async move { Html(html) }));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let opts = AutoOpts {
            tier: AutoTier::Http,
            public_only: false,
            cache_policy: CachePolicy::Disabled,
            ..AutoOpts::default()
        };
        let ctx = AutoContext::new(&opts).unwrap();
        let mut reports = Vec::new();
        run_auto_batch(&ctx, vec![(url.clone(), None)], &opts, |report| {
            reports.push(report);
        })
        .await
        .unwrap();

        let [batch] = reports.as_slice() else {
            panic!("expected one report");
        };
        assert!(batch.ok, "{batch:?}");
        assert_eq!(batch.attempts.len(), 1);
        assert!(batch.waf_vendor.is_none());
        assert!(batch.xxh64.is_some() && batch.simhash64.is_none());

        let single = run_auto_one(&ctx, &url, None, &opts).await;
        assert_eq!(batch.xxh64, single.xxh64);
        assert!(single.simhash64.is_some());
    }

    #[tokio::test]
    async fn tier2_escalates_to_tier3_quickjs_sandbox_without_chrome() {
        if !rc_native::js_sandbox_available() {
            return;
        }
        let dir = temp_dir("tier3");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());

        let app = Router::new()
            .route(
                "/spa",
                get(|| async {
                    Html(
                        r#"<!DOCTYPE html><html><head><title>SPA App</title></head><body>
                        <div id="app"></div>
                        <script>
                        var xhr = new XMLHttpRequest();
                        xhr.open('GET', '/api/article.json', false);
                        xhr.send();
                        var data = JSON.parse(xhr.responseText);
                        var el = document.getElementById('app');
                        el.innerHTML = '<h1>' + data.title + '</h1><p>' + data.body + '</p>';
                        </script>
                        </body></html>"#,
                    )
                }),
            )
            .route(
                "/api/article.json",
                get(|| async {
                    (
                        [(
                            axum::http::header::CONTENT_TYPE,
                            AxumHeaderValue::from_static("application/json"),
                        )],
                        r#"{"title":"Rendered by QuickJS","body":"This article content was fetched and rendered inside the embedded QuickJS-NG sandbox without launching Chrome."}"#,
                    )
                }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut opts = test_opts(&dir);
        opts.chrome_path = Some("/nonexistent-chrome-binary".into());
        let ctx = AutoContext::new(&opts).unwrap();

        let report = run_auto_one(&ctx, &format!("{base}/spa"), None, &opts).await;
        assert!(
            report.ok,
            "expected Tier 3 QuickJS success, got: {report:?}"
        );
        assert_eq!(report.tier.as_deref(), Some("js"));
        assert!(report.markdown.contains("Rendered by QuickJS"));
        assert!(report.markdown.contains("embedded QuickJS-NG sandbox"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn slicing_views_truncation_wrapping_and_field_filtering() {
        let dir = temp_dir("slice");
        let html_path = dir.join("doc.html");
        std::fs::write(
            &html_path,
            r#"<html><head><title>Guide</title></head><body><main>
            <h1>Guide</h1>
            <p>Intro paragraph about RustCrawl architecture and slicing pipelines.</p>
            <h2>Install</h2>
            <p>Run cargo build to compile the fast zero-DOM native engine.</p>
            <h2>Metrics</h2>
            <p>Benchmark numbers are shown below for throughput comparison.</p>
            <table>
              <tr><th>Tier</th><th>Speed</th></tr>
              <tr><td>HTTP</td><td>1ms</td></tr>
              <tr><td>QuickJS</td><td>4ms</td></tr>
            </table>
            <p>See <a href="https://example.org/docs">Documentation</a> for details.</p>
            </main></body></html>"#,
        )
        .unwrap();

        let base_opts = test_opts(&dir);
        let ctx = AutoContext::new(&base_opts).unwrap();
        let path_str = html_path.to_str().unwrap();

        // Outline
        let mut o = base_opts.clone();
        o.view = SliceView::Outline;
        let r = run_auto_one(&ctx, path_str, None, &o).await;
        assert!(r.ok);
        assert!(r.outline.as_ref().is_some_and(|e| e.len() >= 3));
        assert!(r.markdown.contains("Install"));

        // Section
        let mut o = base_opts.clone();
        o.view = SliceView::Section("Install".into());
        let r = run_auto_one(&ctx, path_str, None, &o).await;
        assert!(r.ok);
        assert!(r.markdown.contains("cargo build"));
        assert!(!r.markdown.contains("Benchmark numbers"));

        // Query
        let mut o = base_opts.clone();
        o.view = SliceView::Query("throughput comparison".into());
        let r = run_auto_one(&ctx, path_str, None, &o).await;
        assert!(r.ok);
        assert_eq!(r.query_matched, Some(true));
        assert!(r.markdown.contains("Benchmark numbers"));

        // Tables
        let mut o = base_opts.clone();
        o.view = SliceView::Tables;
        let r = run_auto_one(&ctx, path_str, None, &o).await;
        assert!(r.ok);
        assert_eq!(r.tables.as_ref().map(Vec::len), Some(1));
        assert!(r.markdown.contains("| HTTP | 1ms |"));

        // Select
        let mut o = base_opts.clone();
        o.view = SliceView::Select("h2".into());
        let r = run_auto_one(&ctx, path_str, None, &o).await;
        assert!(r.ok);
        assert!(r.markdown.contains("Install"));
        assert!(!r.markdown.contains("Intro paragraph"));

        // Links
        let mut o = base_opts.clone();
        o.view = SliceView::Links;
        let r = run_auto_one(&ctx, path_str, None, &o).await;
        assert!(r.ok);
        assert_eq!(
            r.links.as_deref(),
            Some(&["https://example.org/docs".to_string()][..])
        );

        // max_chars + token_budget + wrap_untrusted + to_json_value
        let mut o = base_opts.clone();
        o.max_chars = Some(80);
        o.token_budget = Some(15);
        o.wrap_untrusted = true;
        let r = run_auto_one(&ctx, path_str, None, &o).await;
        assert!(r.ok);
        assert!(r.truncated);
        assert!(r.markdown.starts_with("<<<UNTRUSTED id="));
        assert!(r.markdown.contains("<<<END UNTRUSTED id="));
        let json = r.to_json_value(&["title".into(), "markdown".into()]);
        let obj = json.as_object().unwrap();
        assert!(obj.contains_key("ok"));
        assert!(obj.contains_key("title"));
        assert!(obj.contains_key("markdown"));
        assert!(!obj.contains_key("elapsed_ms"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sqlite_cache_hit_miss_and_public_only_isolation() {
        let dir = temp_dir("cache");
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().route(
            "/cached",
            get(move || {
                let h = Arc::clone(&hits_clone);
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    Html("<main><h1>Cached Page</h1><p>Long enough body text to satisfy judge extraction without thinning.</p></main>")
                }
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let url = format!("{base}/cached");

        // CacheOnly miss returns NotFound ("cache_miss").
        let mut co = test_opts(&dir);
        co.cache_policy = CachePolicy::CacheOnly;
        let ctx_priv = AutoContext::new(&co).unwrap();
        let miss = run_auto_one(&ctx_priv, &url, None, &co).await;
        assert!(!miss.ok);
        assert_eq!(miss.error_kind, FailKind::NotFound);
        assert_eq!(miss.error_message.as_deref(), Some("cache_miss"));

        // Fetch live under private policy -> populates cache with public_only=false.
        let opts_priv = test_opts(&dir);
        let r1 = run_auto_one(&ctx_priv, &url, None, &opts_priv).await;
        assert!(r1.ok);
        assert_eq!(r1.source.as_deref(), Some("live"));
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Second private fetch hits cache without calling server.
        let r2 = run_auto_one(&ctx_priv, &url, None, &opts_priv).await;
        assert!(r2.ok);
        assert_eq!(r2.source.as_deref(), Some("cached"));
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Public-only caller must be rejected BEFORE cache lookup (SSRF isolation).
        let opts_pub = AutoOpts {
            public_only: true,
            allow_private: false,
            cache_dir: Some(dir.clone()),
            ..Default::default()
        };
        let ctx_pub = AutoContext::new(&opts_pub).unwrap();
        let blocked = run_auto_one(&ctx_pub, &url, None, &opts_pub).await;
        assert!(!blocked.ok);
        assert_eq!(blocked.error_kind, FailKind::InvalidUrl);
        assert_eq!(blocked.exit_code(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn typed_failures_and_exact_exit_codes_zero_to_six() {
        let dir = temp_dir("codes");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());

        let app = Router::new()
            .route(
                "/ok",
                get(|| async {
                    Html("<main><h1>Page Title</h1><p>Sufficient readable prose content for exit code zero verification across the full adaptive extraction pipeline.</p></main>")
                }),
            )
            .route("/notfound", get(|| async { (StatusCode::NOT_FOUND, Html("<h1>Not Found</h1>")) }))
            .route("/blocked", get(|| async { (StatusCode::FORBIDDEN, Html("<h1>Access Denied</h1>")) }))
            .route("/login", get(|| async { (StatusCode::UNAUTHORIZED, Html("<h1>Sign in</h1>")) }))
            .route("/timeout", get(|| async { (StatusCode::GATEWAY_TIMEOUT, Html("<h1>504 Gateway Timeout</h1>")) }));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut opts = test_opts(&dir);
        opts.tier = AutoTier::Http;
        let ctx = AutoContext::new(&opts).unwrap();

        // 0: ok
        let r0 = run_auto_one(&ctx, &format!("{base}/ok"), None, &opts).await;
        assert_eq!(
            (r0.ok, r0.error_kind, r0.exit_code()),
            (true, FailKind::None, 0)
        );

        // 1: NotFound
        let r1 = run_auto_one(&ctx, &format!("{base}/notfound"), None, &opts).await;
        assert_eq!(
            (r1.ok, r1.error_kind, r1.exit_code()),
            (false, FailKind::NotFound, 1)
        );

        // 2: InvalidUrl (SSRF / bad URL)
        let r2 = run_auto_one(&ctx, "not-a-valid-url", None, &opts).await;
        assert_eq!(
            (r2.ok, r2.error_kind, r2.exit_code()),
            (false, FailKind::InvalidUrl, 2)
        );

        // 3: Timeout (retryable)
        let r3 = run_auto_one(&ctx, &format!("{base}/timeout"), None, &opts).await;
        assert_eq!(
            (r3.ok, r3.error_kind, r3.exit_code(), r3.retryable),
            (false, FailKind::Timeout, 3, true)
        );

        // 4: Blocked
        let r4 = run_auto_one(&ctx, &format!("{base}/blocked"), None, &opts).await;
        assert_eq!(
            (r4.ok, r4.error_kind, r4.exit_code()),
            (false, FailKind::Blocked, 4)
        );

        // 5: LoginRequired
        let r5 = run_auto_one(&ctx, &format!("{base}/login"), None, &opts).await;
        assert_eq!(
            (r5.ok, r5.error_kind, r5.exit_code()),
            (false, FailKind::LoginRequired, 5)
        );

        // 6: SelectNoMatch, SectionNoMatch, TablesNoMatch
        let mut s_opts = opts.clone();
        s_opts.view = SliceView::Select("div.does-not-exist".into());
        let r6a = run_auto_one(&ctx, &format!("{base}/ok"), None, &s_opts).await;
        assert_eq!(
            (r6a.ok, r6a.error_kind, r6a.exit_code()),
            (false, FailKind::SelectNoMatch, 6)
        );

        let mut sec_opts = opts.clone();
        sec_opts.view = SliceView::Section("Nonexistent Section".into());
        let r6b = run_auto_one(&ctx, &format!("{base}/ok"), None, &sec_opts).await;
        assert_eq!(
            (r6b.ok, r6b.error_kind, r6b.exit_code()),
            (false, FailKind::SectionNoMatch, 6)
        );

        let mut tbl_opts = opts.clone();
        tbl_opts.view = SliceView::Tables;
        let r6c = run_auto_one(&ctx, &format!("{base}/ok"), None, &tbl_opts).await;
        assert_eq!(
            (r6c.ok, r6c.error_kind, r6c.exit_code()),
            (false, FailKind::TablesNoMatch, 6)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validation_rejects_forbidden_headers_conflicting_opts_and_world_readable_tokens() {
        assert!(validate_custom_header("Host", "evil.com").is_err());
        assert!(validate_custom_header("Sec-Fetch-Site", "none").is_err());
        assert!(validate_custom_header("Proxy-Authorization", "x").is_err());
        assert!(validate_custom_header("X-Test", "bad\r\nvalue").is_err());
        assert!(validate_custom_header("X-Api-Key", "ok-123").is_ok());

        let mut opts = AutoOpts {
            public_only: true,
            allow_private: false,
            proxies: vec!["http://127.0.0.1:8080".into()],
            ..Default::default()
        };
        assert!(validate_auto_opts(&opts).is_err());
        opts.allow_private = true;
        assert!(validate_auto_opts(&opts).is_ok());

        let mut opts = AutoOpts {
            cookie: Some("a=1".into()),
            state_file: Some(PathBuf::from("/tmp/s.json")),
            ..Default::default()
        };
        assert!(validate_auto_opts(&opts).is_err());

        opts = AutoOpts {
            tier: AutoTier::Http,
            wait_for: Some("#app".into()),
            ..Default::default()
        };
        assert!(validate_auto_opts(&opts).is_err());

        opts = AutoOpts {
            by_hand: true,
            is_batch: true,
            ..Default::default()
        };
        assert!(validate_auto_opts(&opts).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = temp_dir("tok");
            let tok_path = dir.join("token.txt");
            let mut f = std::fs::File::create(&tok_path).unwrap();
            writeln!(f, "secret-token").unwrap();
            std::fs::set_permissions(&tok_path, std::fs::Permissions::from_mode(0o644)).unwrap();

            let tok_opts = AutoOpts {
                token_files: vec![("example.com".into(), tok_path.clone())],
                ..Default::default()
            };
            assert!(validate_auto_opts(&tok_opts).is_err());

            std::fs::set_permissions(&tok_path, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert!(validate_auto_opts(&tok_opts).is_ok());
            let (name, val) = load_token_header(&tok_path).unwrap();
            assert_eq!(
                (name.as_str(), val.as_str()),
                ("Authorization", "Bearer secret-token")
            );

            // A symlink planted at the token path must fail instead of being followed.
            let link = dir.join("token-link.txt");
            std::os::unix::fs::symlink(&tok_path, &link).unwrap();
            assert!(
                load_token_header(&link).is_err(),
                "symlinked token must be refused"
            );

            // Token files stay on the HTTP tier and never reach the browser.
            let scoped = AutoOpts {
                headers: vec![("X-Site".into(), "1".into())],
                token_files: vec![("example.com".into(), tok_path.clone())],
                ..Default::default()
            };
            let browser = browser_extra_headers(&scoped);
            assert_eq!(browser, vec![("X-Site".to_string(), "1".to_string())]);
            assert!(
                !browser
                    .iter()
                    .any(|(name, _)| name.eq_ignore_ascii_case("Authorization")),
                "the browser tier must never see --token-file headers"
            );
            let https_target = Url::parse("https://example.com/private").unwrap();
            assert_eq!(
                matching_token_header(&https_target, &scoped.token_files, None),
                Some((
                    "Authorization".to_string(),
                    "Bearer secret-token".to_string()
                ))
            );
            let other_host = Url::parse("https://other.example.com/private").unwrap();
            assert!(matching_token_header(&other_host, &scoped.token_files, None).is_none());
            let plain = Url::parse("http://example.com/private").unwrap();
            assert!(
                matching_token_header(&plain, &scoped.token_files, None).is_none(),
                "token files are HTTPS-only"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn transport_errors_are_reported_without_the_request_url() {
        let client = reqwest::Client::new();
        let err = client
            .get("http://127.0.0.1:1/page?api_key=super-secret-value")
            .send()
            .await
            .expect_err("port 1 refuses connections");
        assert!(
            err.to_string().contains("super-secret-value"),
            "reqwest includes the URL by default: {err}"
        );
        let text = transport_error_text(err);
        assert!(
            !text.contains("super-secret-value"),
            "query secrets must never appear in reports: {text}"
        );
    }
}
