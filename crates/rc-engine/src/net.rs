//! SSRF-safe DNS-pinned HTTP/2 fetcher with LRU robots.txt cache and charset decoding.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{self, HeaderMap, HeaderValue};
use tokio::sync::OnceCell;
use url::Url;

use crate::error::{Error, Result};
use crate::robots::Robots;
use crate::url_norm::path_and_query;

pub const DEFAULT_MAX_BODY: usize = 4 * 1024 * 1024;
pub const HARD_MAX_BODY: usize = 32 * 1024 * 1024;
pub const MAX_REDIRECTS: usize = 5;
const ROBOTS_CAP: usize = 500 * 1024;
const ROBOTS_TTL: Duration = Duration::from_secs(3600);
const ROBOTS_DENY_TTL: Duration = Duration::from_secs(300);
const MAX_ROBOTS_HOSTS: usize = 512;
const MAX_RETRY_AFTER: Duration = Duration::from_secs(15);
const RETRY_BACKOFF: [Duration; 2] = [Duration::from_millis(200), Duration::from_millis(500)];
const RETRY_JITTER_MS: u64 = 100;
const DNS_TTL: Duration = Duration::from_secs(30);
const MAX_DNS_ENTRIES: usize = 512;

/// CIDR network prefix (IPv4 or IPv6) for operator-trusted egress allowlists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpNet {
    addr: IpAddr,
    prefix: u8,
}

impl IpNet {
    pub fn new(addr: IpAddr, prefix: u8) -> Result<Self> {
        let max = match addr {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        if prefix > max {
            return Err(Error::InvalidInput(format!(
                "invalid CIDR prefix /{prefix} for {addr}"
            )));
        }
        Ok(Self { addr, prefix })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.addr, ip) {
            (IpAddr::V4(net), IpAddr::V4(target)) => {
                if self.prefix == 0 {
                    return true;
                }
                let mask = u32::MAX << (32 - self.prefix);
                (u32::from(net) & mask) == (u32::from(target) & mask)
            }
            (IpAddr::V6(net), IpAddr::V6(target)) => {
                if self.prefix == 0 {
                    return true;
                }
                let mask = u128::MAX << (128 - self.prefix);
                (u128::from(net) & mask) == (u128::from(target) & mask)
            }
            _ => false,
        }
    }
}

impl FromStr for IpNet {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        let trimmed = s.trim();
        if let Some((ip_str, prefix_str)) = trimmed.split_once('/') {
            let addr: IpAddr = ip_str
                .parse()
                .map_err(|_| Error::InvalidInput(format!("invalid CIDR IP: {trimmed}")))?;
            let prefix: u8 = prefix_str
                .parse()
                .map_err(|_| Error::InvalidInput(format!("invalid CIDR prefix: {trimmed}")))?;
            Self::new(addr, prefix)
        } else {
            let addr: IpAddr = trimmed
                .parse()
                .map_err(|_| Error::InvalidInput(format!("invalid CIDR or IP: {trimmed}")))?;
            let prefix = match addr {
                IpAddr::V4(_) => 32,
                IpAddr::V6(_) => 128,
            };
            Self::new(addr, prefix)
        }
    }
}

#[derive(Debug, Clone)]
pub struct FetchConfig {
    pub user_agent: String,
    pub timeout: Duration,
    pub max_body_bytes: usize,
    pub respect_robots: bool,
    pub allow_private_for_tests: bool,
    pub accept_language: String,
    /// Optional explicit proxy URL (`http://`, `https://`, `socks5://`, `socks5h://`).
    pub proxy: Option<String>,
    /// Delegate destination IP/DNS verification to the configured proxy's egress policy.
    pub allow_private_proxy: bool,
    /// Additional operator-trusted destination CIDRs (e.g. `198.18.0.0/15` for fake-IP TUN).
    pub allowed_cidrs: Vec<IpNet>,
}

impl Default for FetchConfig {
    fn default() -> Self {
        Self {
            user_agent: format!("rustcrawl/{}", env!("CARGO_PKG_VERSION")),
            timeout: Duration::from_secs(12),
            max_body_bytes: DEFAULT_MAX_BODY,
            respect_robots: true,
            allow_private_for_tests: false,
            accept_language: "en-US,en;q=0.9,ja;q=0.8".into(),
            proxy: None,
            allow_private_proxy: false,
            allowed_cidrs: Vec::new(),
        }
    }
}

/// Returns true if any standard proxy environment variable is set and non-empty.
pub fn has_env_proxy() -> bool {
    [
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
    ]
    .iter()
    .any(|k| std::env::var(k).is_ok_and(|v| !v.trim().is_empty()))
}

#[derive(Debug, Clone, Default)]
pub struct FetchHeaders {
    pub custom: HashMap<String, String>,
    pub if_none_match: Option<String>,
    pub if_modified_since: Option<String>,
}

#[derive(Debug, Clone)]
pub enum Payload {
    Html {
        body: String,
        content_type: String,
        x_robots: Option<String>,
        link: Option<String>,
    },
    Text {
        body: String,
        content_type: String,
    },
    Binary {
        bytes: Vec<u8>,
        content_type: String,
    },
    NotModified,
}

#[derive(Debug, Clone)]
pub struct Response {
    pub url: String,
    pub status: u16,
    pub redirects: u16,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub elapsed_ms: u64,
    pub payload: Payload,
}

/// Checks whether `ip` is globally routable.
pub fn is_global(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_global_v4(v4),
        IpAddr::V6(v6) => is_global_v6(v6),
    }
}

fn is_global_v4(v4: Ipv4Addr) -> bool {
    let [a, b, c, _] = v4.octets();
    !(a == 0
        || a == 10
        || a == 127
        || a >= 224
        || (a == 100 && (64..128).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..32).contains(&b))
        || (a == 192 && b == 168)
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 0 && c == 2)
        || (a == 192 && b == 88 && c == 99)
        || (a == 198 && (18..=19).contains(&b))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113))
}

fn is_global_v6(v6: Ipv6Addr) -> bool {
    if let Some(m) = v6.to_ipv4_mapped() {
        return is_global_v4(m);
    }
    let s = v6.segments();
    // Deprecated IPv4-compatible addresses `::a.b.c.d`.
    if s[..6].iter().all(|&x| x == 0) && (s[6] | s[7]) != 0 {
        return is_global_v4(Ipv4Addr::new(
            (s[6] >> 8) as u8,
            (s[6] & 0xff) as u8,
            (s[7] >> 8) as u8,
            (s[7] & 0xff) as u8,
        ));
    }
    // NAT64 `64:ff9b::/96` and local-use NAT64 `64:ff9b:1::/48` (RFC 8215).
    if s[0] == 0x0064 && s[1] == 0xff9b && ((s[2..6].iter().all(|&x| x == 0)) || s[2] == 0x0001) {
        return is_global_v4(Ipv4Addr::new(
            (s[6] >> 8) as u8,
            (s[6] & 0xff) as u8,
            (s[7] >> 8) as u8,
            (s[7] & 0xff) as u8,
        ));
    }
    // 6to4 `2002::/16`.
    if s[0] == 0x2002 {
        return is_global_v4(Ipv4Addr::new(
            (s[1] >> 8) as u8,
            (s[1] & 0xff) as u8,
            (s[2] >> 8) as u8,
            (s[2] & 0xff) as u8,
        ));
    }
    !(v6.is_unspecified()
        || v6.is_loopback()
        || v6.is_multicast()
        || (s[0] & 0xfe00) == 0xfc00
        || (s[0] & 0xffc0) == 0xfe80
        || (s[0] & 0xffc0) == 0xfec0
        || (s[0] == 0x0000 && s[1] == 0 && s[2] == 0 && s[3] == 0 && s[4] == 0xffff)
        || (s[0] == 0x2001 && s[1] == 0x0db8)
        || (s[0] == 0x2001 && s[1] == 0x0000)
        || (s[0] == 0x2001 && (s[1] & 0xfff0) == 0x0020)
        || (s[0] == 0x3fff && (s[1] & 0xf000) == 0)
        || s[0] == 0x5f00
        || (s[0] == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0))
}

/// Returns true for a globally routable unicast address.
pub(crate) fn is_public_ip(ip: IpAddr) -> bool {
    is_global(ip)
}

pub(crate) fn is_allowed_ip(ip: IpAddr, allowed_cidrs: &[IpNet]) -> bool {
    is_global(ip) || allowed_cidrs.iter().any(|c| c.contains(ip))
}

pub fn validate_public_url(raw: &str) -> Result<Url> {
    validate_public_url_with_cidrs(raw, &[])
}

pub fn validate_public_url_with_cidrs(raw: &str, allowed_cidrs: &[IpNet]) -> Result<Url> {
    let url = Url::parse(raw.trim()).map_err(|_| Error::InvalidInput("invalid URL".into()))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(Error::InvalidInput(
            "only http and https URLs are supported".into(),
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Error::InvalidInput(
            "URL credentials are not allowed".into(),
        ));
    }
    let host = url
        .host_str()
        .ok_or_else(|| Error::InvalidInput("missing URL host".into()))?;
    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".localhost") {
        return Err(Error::BlockedAddress(host.to_string()));
    }
    let bare = lower.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = bare.parse::<IpAddr>()
        && !is_allowed_ip(ip, allowed_cidrs)
    {
        return Err(Error::BlockedAddress(ip.to_string()));
    }
    Ok(url)
}

/// Caches policy-approved addresses only, so a hit needs no re-validation.
#[derive(Default)]
struct DnsCache(Mutex<HashMap<String, (Instant, Vec<SocketAddr>)>>);

impl DnsCache {
    fn get(&self, host: &str) -> Option<Vec<SocketAddr>> {
        let map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        map.get(host)
            .filter(|(at, _)| at.elapsed() < DNS_TTL)
            .map(|(_, addrs)| addrs.clone())
    }

    fn put(&self, host: String, addrs: Vec<SocketAddr>) {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= MAX_DNS_ENTRIES && !map.contains_key(&host) {
            map.retain(|_, (at, _)| at.elapsed() < DNS_TTL);
            if map.len() >= MAX_DNS_ENTRIES
                && let Some(oldest) = map
                    .iter()
                    .min_by_key(|(_, (at, _))| *at)
                    .map(|(k, _)| k.clone())
            {
                map.remove(&oldest);
            }
        }
        map.insert(host, (Instant::now(), addrs));
    }
}

pub(crate) fn public_dns_resolver() -> Arc<PolicyResolver> {
    Arc::new(PolicyResolver {
        allowed_cidrs: Arc::from([]),
        cache: Arc::default(),
    })
}

pub(crate) struct PolicyResolver {
    allowed_cidrs: Arc<[IpNet]>,
    cache: Arc<DnsCache>,
}

impl Resolve for PolicyResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        let allowed = Arc::clone(&self.allowed_cidrs);
        let cache = Arc::clone(&self.cache);
        Box::pin(async move {
            if let Some(hit) = cache.get(&host) {
                let iter: Addrs = Box::new(hit.into_iter());
                return Ok(iter);
            }
            let addrs = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
            let global: Vec<SocketAddr> =
                addrs.filter(|a| is_allowed_ip(a.ip(), &allowed)).collect();
            if global.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("blocked non-public address for {host}"),
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            cache.put(host, global.clone());
            let iter: Addrs = Box::new(global.into_iter());
            Ok(iter)
        })
    }
}

type RobotsCell = Arc<OnceCell<Arc<Robots>>>;

struct RobotsLru {
    map: HashMap<String, (Instant, Duration, Arc<Robots>)>,
    order: VecDeque<String>,
    // Shares the cache lock so a miss and joining a flight are one atomic step.
    pending: HashMap<String, RobotsCell>,
}

/// Drops an abandoned flight when its last caller completes or is cancelled.
struct RobotsFlight<'a> {
    cache: &'a Mutex<RobotsLru>,
    origin: &'a str,
    cell: RobotsCell,
}

impl Drop for RobotsFlight<'_> {
    fn drop(&mut self) {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        // Two owners means only the map and this guard remain.
        if Arc::strong_count(&self.cell) == 2
            && let Some(current) = cache.pending.get(self.origin)
            && Arc::ptr_eq(current, &self.cell)
        {
            cache.pending.remove(self.origin);
        }
    }
}

impl RobotsLru {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            pending: HashMap::new(),
        }
    }

    fn get(&mut self, origin: &str) -> Option<Arc<Robots>> {
        let (ts, ttl, r) = self.map.get(origin)?;
        if ts.elapsed() >= *ttl {
            return None;
        }
        let index = self.order.iter().position(|k| k == origin)?;
        let key = self.order.remove(index)?;
        self.order.push_back(key);
        Some(Arc::clone(r))
    }

    fn put(&mut self, origin: String, robots: Arc<Robots>, ttl: Duration) {
        if let Some(pos) = self.order.iter().position(|k| k == &origin) {
            self.order.remove(pos);
        } else if self.map.len() >= MAX_ROBOTS_HOSTS
            && let Some(old) = self.order.pop_front()
        {
            self.map.remove(&old);
        }
        self.order.push_back(origin.clone());
        self.map.insert(origin, (Instant::now(), ttl, robots));
    }
}

#[derive(Clone)]
pub struct FetchClient {
    client: reqwest::Client,
    cfg: Arc<FetchConfig>,
    robots: Arc<Mutex<RobotsLru>>,
}

impl FetchClient {
    pub fn new(mut cfg: FetchConfig) -> Result<Self> {
        cfg.max_body_bytes = cfg.max_body_bytes.clamp(1024, HARD_MAX_BODY);
        let explicit_proxy = cfg
            .proxy
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let env_proxy = has_env_proxy();

        if cfg.allow_private_proxy && explicit_proxy.is_none() && !env_proxy {
            return Err(Error::InvalidInput(
                "--allow-private-proxy requires --proxy or HTTP_PROXY/HTTPS_PROXY/ALL_PROXY".into(),
            ));
        }

        let mut b = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(cfg.timeout)
            .connect_timeout(Duration::from_secs(5))
            .user_agent(&cfg.user_agent)
            .pool_max_idle_per_host(12);

        if let Some(ref proxy_url) = explicit_proxy {
            let parsed = Url::parse(proxy_url)
                .map_err(|_| Error::InvalidInput("invalid proxy URL".into()))?;
            if !matches!(parsed.scheme(), "http" | "https" | "socks5" | "socks5h") {
                return Err(Error::InvalidInput(
                    "proxy URL must use http, https, socks5, or socks5h".into(),
                ));
            }
            let proxy = reqwest::Proxy::all(proxy_url)
                .map_err(|e| Error::InvalidInput(format!("invalid proxy configuration: {e}")))?
                .no_proxy(reqwest::NoProxy::from_env());
            b = b.proxy(proxy);
        } else if !cfg.allow_private_proxy {
            b = b.no_proxy();
        }

        // Delegate DNS/IP checks to the proxy only when --allow-private-proxy is active
        // with a verified proxy configuration; otherwise pin DNS via PolicyResolver.
        if !cfg.allow_private_for_tests && !cfg.allow_private_proxy {
            b = b.dns_resolver(Arc::new(PolicyResolver {
                allowed_cidrs: Arc::from(cfg.allowed_cidrs.as_slice()),
                cache: Arc::default(),
            }));
        }
        let client = b
            .build()
            .map_err(|e| Error::Network(format!("HTTP client init failed: {e}")))?;
        Ok(Self {
            client,
            cfg: Arc::new(cfg),
            robots: Arc::new(Mutex::new(RobotsLru::new())),
        })
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.client
    }

    pub fn config(&self) -> &FetchConfig {
        &self.cfg
    }

    /// Fetches a URL, following redirects and retrying transient failures twice.
    pub async fn get(
        &self,
        raw_url: &str,
        headers: &FetchHeaders,
        respect_robots: Option<bool>,
        timeout: Option<Duration>,
    ) -> Result<Response> {
        let started = Instant::now();
        let mut current = self.check_url(raw_url)?;
        let check_robots = respect_robots.unwrap_or(self.cfg.respect_robots);
        let req_timeout = timeout.unwrap_or(self.cfg.timeout);
        let total_budget = req_timeout.saturating_mul(2).min(Duration::from_secs(90));
        let mut hops = 0u16;
        let mut retries = 0usize;

        loop {
            let remaining = total_budget
                .checked_sub(started.elapsed())
                .filter(|d| !d.is_zero())
                .ok_or(Error::Timeout(total_budget.as_millis() as u64))?;
            let hop_timeout = req_timeout.min(remaining);

            if check_robots {
                let robots = self.robots_for(&current).await;
                if !robots.is_allowed(&path_and_query(&current)) {
                    return Err(Error::RobotsDenied(current.to_string()));
                }
            }
            let mut req = self
                .client
                .get(current.clone())
                .timeout(hop_timeout)
                .header(header::ACCEPT_LANGUAGE, &self.cfg.accept_language)
                .header(
                    header::ACCEPT,
                    "text/html,application/xhtml+xml,application/xml;q=0.9,application/json;q=0.8,*/*;q=0.5",
                );

            // Apply caller-supplied headers and validators strictly on hop 0.
            if hops == 0 {
                for (k, v) in headers.custom.iter().take(24) {
                    if let (Ok(name), Ok(val)) = (
                        header::HeaderName::from_bytes(k.as_bytes()),
                        HeaderValue::from_str(v),
                    ) {
                        let lower = name.as_str();
                        if matches!(
                            lower,
                            "host"
                                | "connection"
                                | "content-length"
                                | "transfer-encoding"
                                | "te"
                                | "upgrade"
                                | "expect"
                                | "keep-alive"
                                | "proxy-authorization"
                                | "proxy-connection"
                        ) {
                            continue;
                        }
                        req = req.header(name, val);
                    }
                }
                if let Some(inm) = &headers.if_none_match {
                    req = req.header(header::IF_NONE_MATCH, inm);
                }
                if let Some(ims) = &headers.if_modified_since {
                    req = req.header(header::IF_MODIFIED_SINCE, ims);
                }
            }

            // After a retry, the last hop's shrunken timeout would understate the wait.
            let timed_out = |retries: usize| {
                let spent = if retries == 0 {
                    hop_timeout
                } else {
                    started.elapsed()
                };
                Error::Timeout(spent.as_millis() as u64)
            };
            let resp = match req.send().await {
                Ok(resp) => resp,
                Err(e) => {
                    if error_chain_is_blocked(&e) {
                        return Err(Error::BlockedAddress(
                            current.host_str().unwrap_or_default().to_string(),
                        ));
                    }
                    if (e.is_timeout() || e.is_connect() || e.is_request())
                        && wait_for_retry(&mut retries, None, started, total_budget).await
                    {
                        continue;
                    }
                    return Err(if e.is_timeout() {
                        timed_out(retries)
                    } else {
                        Error::Network(e.to_string())
                    });
                }
            };
            let status = resp.status();
            let hdrs = resp.headers().clone();

            if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
                if hops as usize >= MAX_REDIRECTS {
                    return Err(Error::RedirectLimit(format!(
                        "exceeded {MAX_REDIRECTS} hops"
                    )));
                }
                let loc = hdrs
                    .get(header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| Error::RedirectLimit("missing Location".into()))?;
                let next = current
                    .join(loc)
                    .map_err(|_| Error::RedirectLimit("invalid Location".into()))?;
                current = self.check_url(next.as_str())?;
                hops += 1;
                continue;
            }

            if matches!(status.as_u16(), 429 | 502 | 503 | 504)
                && wait_for_retry(&mut retries, retry_after(&hdrs), started, total_budget).await
            {
                continue;
            }

            let etag = hdr_val(&hdrs, header::ETAG);
            let last_modified = hdr_val(&hdrs, header::LAST_MODIFIED);

            if status == reqwest::StatusCode::NOT_MODIFIED {
                if hops != 0
                    || (headers.if_none_match.is_none() && headers.if_modified_since.is_none())
                {
                    return Err(Error::UpstreamStatus {
                        status: 304,
                        retry_after: None,
                    });
                }
                return Ok(Response {
                    url: current.to_string(),
                    status: 304,
                    redirects: hops,
                    etag,
                    last_modified,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    payload: Payload::NotModified,
                });
            }

            if !status.is_success() {
                return Err(Error::UpstreamStatus {
                    status: status.as_u16(),
                    retry_after: retry_after(&hdrs).map(|d| d.as_secs()),
                });
            }

            let content_type =
                hdr_val(&hdrs, header::CONTENT_TYPE).unwrap_or_else(|| "text/html".into());
            let x_robots = hdrs
                .get_all("x-robots-tag")
                .iter()
                .filter_map(|value| value.to_str().ok())
                .map(str::to_owned)
                .reduce(|mut headers, value| {
                    headers.push('\n');
                    headers.push_str(&value);
                    headers
                });
            let link = hdrs
                .get_all(header::LINK)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .map(str::to_owned)
                .reduce(|mut a, b| {
                    a.push_str(", ");
                    a.push_str(&b);
                    a
                });

            let body = read_capped(resp, self.cfg.max_body_bytes, hop_timeout, false).await;
            let bytes = match body {
                Ok(bytes) => bytes,
                Err(e @ (Error::Timeout(_) | Error::Network(_))) => {
                    if wait_for_retry(&mut retries, None, started, total_budget).await {
                        continue;
                    }
                    return Err(match e {
                        Error::Timeout(_) => timed_out(retries),
                        other => other,
                    });
                }
                Err(e) => return Err(e),
            };
            let media = content_type
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let payload = if bytes.starts_with(&[0x1f, 0x8b]) {
                Payload::Binary {
                    bytes,
                    content_type,
                }
            } else if media.contains("html") || media.is_empty() {
                Payload::Html {
                    body: decode_body_owned(bytes, &content_type),
                    content_type,
                    x_robots,
                    link,
                }
            } else if media.starts_with("text/") || media.contains("json") || media.contains("xml")
            {
                Payload::Text {
                    body: decode_body_owned(bytes, &content_type),
                    content_type,
                }
            } else {
                Payload::Binary {
                    bytes,
                    content_type,
                }
            };

            return Ok(Response {
                url: current.to_string(),
                status: status.as_u16(),
                redirects: hops,
                etag,
                last_modified,
                elapsed_ms: started.elapsed().as_millis() as u64,
                payload,
            });
        }
    }

    /// Returns the origin's cached policy; concurrent misses share one fetch.
    pub async fn robots_for(&self, url: &Url) -> Arc<Robots> {
        let origin = url.origin().ascii_serialization();
        let cell = {
            let mut cache = self.robots.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(hit) = cache.get(&origin) {
                return hit;
            }
            Arc::clone(cache.pending.entry(origin.clone()).or_default())
        };
        let flight = RobotsFlight {
            cache: &self.robots,
            origin: &origin,
            cell,
        };
        // A cancelled initializer hands the fetch to the next waiter.
        let robots = flight
            .cell
            .get_or_init(|| async {
                let robots_url = format!("{origin}/robots.txt");
                let (parsed, ttl) = match self.fetch_robots(&robots_url).await {
                    Ok(Some(text)) => (
                        Arc::new(Robots::parse(&text, product_token(&self.cfg.user_agent))),
                        ROBOTS_TTL,
                    ),
                    Ok(None) => (Arc::new(Robots::default()), ROBOTS_TTL),
                    // RFC 9309: fail closed on 5xx/unreachable with a shorter TTL.
                    Err(_) => (Arc::new(Robots::deny_all()), ROBOTS_DENY_TTL),
                };
                let mut cache = self.robots.lock().unwrap_or_else(|e| e.into_inner());
                cache.put(origin.clone(), Arc::clone(&parsed), ttl);
                cache.pending.remove(&origin);
                parsed
            })
            .await;
        Arc::clone(robots)
    }

    async fn fetch_robots(&self, raw: &str) -> Result<Option<String>> {
        let mut current = self.check_url(raw)?;
        for _ in 0..=MAX_REDIRECTS {
            let resp = self
                .client
                .get(current.clone())
                .timeout(Duration::from_secs(5))
                .send()
                .await
                .map_err(|e| Error::Network(e.to_string()))?;
            let status = resp.status();
            if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
                let Some(loc) = resp
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                else {
                    return Ok(None);
                };
                let next = current
                    .join(loc)
                    .map_err(|_| Error::RedirectLimit("invalid robots Location".into()))?;
                current = self.check_url(next.as_str())?;
                continue;
            }
            if status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                return Err(Error::UpstreamStatus {
                    status: status.as_u16(),
                    retry_after: None,
                });
            }
            if !status.is_success() {
                return Ok(None);
            }
            let bytes = read_capped(resp, ROBOTS_CAP, Duration::from_secs(5), true).await?;
            return Ok(Some(String::from_utf8_lossy(&bytes).into_owned()));
        }
        Err(Error::RedirectLimit("robots exceeded redirect cap".into()))
    }

    pub fn check_url(&self, raw: &str) -> Result<Url> {
        if self.cfg.allow_private_for_tests {
            let parsed =
                Url::parse(raw.trim()).map_err(|_| Error::InvalidInput("invalid URL".into()))?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err(Error::InvalidInput(
                    "only http/https URLs are allowed".into(),
                ));
            }
            if !parsed.username().is_empty() || parsed.password().is_some() {
                return Err(Error::InvalidInput(
                    "URLs with embedded credentials are not allowed".into(),
                ));
            }
            if parsed.host_str().is_none() {
                return Err(Error::InvalidInput("URL missing host".into()));
            }
            Ok(parsed)
        } else {
            validate_public_url_with_cidrs(raw, &self.cfg.allowed_cidrs)
        }
    }
}

fn error_chain_is_blocked(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = cur {
        if let Some(io_err) = e.downcast_ref::<std::io::Error>()
            && io_err.kind() == std::io::ErrorKind::PermissionDenied
        {
            return true;
        }
        if e.to_string().contains("blocked non-public address") {
            return true;
        }
        cur = e.source();
    }
    false
}

/// Returns the product token of `user_agent`, as RFC 9309 user-agent groups match on it.
fn product_token(user_agent: &str) -> &str {
    user_agent
        .split(['/', ' '])
        .find(|token| !token.is_empty())
        .unwrap_or("rustcrawl")
}

fn hdr_val(hdrs: &HeaderMap, name: header::HeaderName) -> Option<String> {
    hdrs.get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Parses `Retry-After` as delta-seconds or an HTTP-date; past dates yield zero.
fn retry_after(hdrs: &HeaderMap) -> Option<Duration> {
    let value = hdrs.get(header::RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(secs) = value.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let at = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    let secs = at
        .timestamp()
        .saturating_sub(chrono::Utc::now().timestamp());
    Some(Duration::from_secs(secs.max(0) as u64))
}

/// Sleeps before the next attempt, or returns false if no retry is allowed.
async fn wait_for_retry(
    retries: &mut usize,
    requested: Option<Duration>,
    started: Instant,
    budget: Duration,
) -> bool {
    let Some(&backoff) = RETRY_BACKOFF.get(*retries) else {
        return false;
    };
    // Never retry earlier than the server asked; give up on long delays instead.
    if requested.is_some_and(|d| d > MAX_RETRY_AFTER) {
        return false;
    }
    let mut seed = [0u8; 8];
    let _ = getrandom::fill(&mut seed);
    let jitter = Duration::from_millis(u64::from_le_bytes(seed) % RETRY_JITTER_MS);
    let wait = requested.unwrap_or(backoff) + jitter;
    if wait >= budget.saturating_sub(started.elapsed()) {
        return false;
    }
    *retries += 1;
    tokio::time::sleep(wait).await;
    true
}

async fn read_capped(
    mut resp: reqwest::Response,
    max_bytes: usize,
    timeout: Duration,
    prefix_only: bool,
) -> Result<Vec<u8>> {
    if !prefix_only
        && let Some(len) = resp.content_length()
        && len > max_bytes as u64
    {
        return Err(Error::BodyLimit(format!("body exceeds {max_bytes} bytes")));
    }
    let expected = resp.content_length().unwrap_or(0).min(max_bytes as u64);
    let mut out = Vec::with_capacity(expected as usize);
    while let Some(chunk) = resp.chunk().await.map_err(|e| {
        if e.is_timeout() {
            Error::Timeout(timeout.as_millis() as u64)
        } else {
            Error::Network(e.to_string())
        }
    })? {
        if prefix_only && chunk.len() >= max_bytes - out.len() {
            out.extend_from_slice(&chunk[..max_bytes - out.len()]);
            break;
        }
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(Error::BodyLimit(format!("body exceeds {max_bytes} bytes")));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

pub fn decode_body(bytes: &[u8], content_type: &str) -> String {
    body_encoding(bytes, content_type)
        .decode(bytes)
        .0
        .into_owned()
}

// Moves valid UTF-8 without copying; BOMs and other charsets take the decoder.
pub(crate) fn decode_body_owned(bytes: Vec<u8>, content_type: &str) -> String {
    let enc = body_encoding(&bytes, content_type);
    if enc != encoding_rs::UTF_8 || bytes.starts_with(b"\xef\xbb\xbf") {
        return enc.decode(&bytes).0.into_owned();
    }
    rc_native::vec_into_utf8(bytes).unwrap_or_else(|b| enc.decode(&b).0.into_owned())
}

fn body_encoding(bytes: &[u8], content_type: &str) -> &'static encoding_rs::Encoding {
    let label = content_type.split(';').skip(1).find_map(|p| {
        let (k, v) = p.trim().split_once('=')?;
        k.trim()
            .eq_ignore_ascii_case("charset")
            .then(|| v.trim().trim_matches(['"', '\'']))
    });
    label
        .and_then(|l| encoding_rs::Encoding::for_label(l.as_bytes()))
        .or_else(|| {
            let media = content_type.split(';').next()?.trim();
            if media.is_empty()
                || media.eq_ignore_ascii_case("text/html")
                || media.eq_ignore_ascii_case("application/xhtml+xml")
            {
                sniff_charset(bytes)
            } else {
                None
            }
        })
        .unwrap_or(encoding_rs::UTF_8)
}

fn extract_charset_param(val: &[u8]) -> Option<&'static encoding_rs::Encoding> {
    for part in val.split(|&b| b == b';') {
        let part = part.trim_ascii();
        let Some(rest) = part.strip_prefix(b"charset") else {
            continue;
        };
        let Some(value) = rest.trim_ascii_start().strip_prefix(b"=") else {
            continue;
        };
        let label: Vec<u8> = value
            .iter()
            .copied()
            .skip_while(|b| b.is_ascii_whitespace() || matches!(b, b'"' | b'\''))
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':'))
            .collect();
        if let Some(enc) = encoding_rs::Encoding::for_label(&label) {
            return Some(enc);
        }
    }
    None
}

fn sniff_meta_attrs(tag: &[u8]) -> Option<&'static encoding_rs::Encoding> {
    let mut i = 4usize; // skip "meta"
    let mut http_equiv_ct = false;
    let mut content_val: Option<&[u8]> = None;
    while i < tag.len() {
        while i < tag.len() && (tag[i].is_ascii_whitespace() || tag[i] == b'/') {
            i += 1;
        }
        let ns = i;
        while i < tag.len() && !tag[i].is_ascii_whitespace() && tag[i] != b'=' && tag[i] != b'/' {
            i += 1;
        }
        if i == ns {
            i += 1;
            continue;
        }
        let name = &tag[ns..i];
        while i < tag.len() && tag[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut val: &[u8] = b"";
        if tag.get(i) == Some(&b'=') {
            i += 1;
            while i < tag.len() && tag[i].is_ascii_whitespace() {
                i += 1;
            }
            if let Some(&q) = tag.get(i).filter(|b| matches!(b, b'"' | b'\'')) {
                i += 1;
                let vs = i;
                while i < tag.len() && tag[i] != q {
                    i += 1;
                }
                val = &tag[vs..i];
                if i < tag.len() {
                    i += 1;
                }
            } else {
                let vs = i;
                while i < tag.len() && !tag[i].is_ascii_whitespace() {
                    i += 1;
                }
                val = &tag[vs..i];
            }
        }
        if name == b"charset" {
            let label: Vec<u8> = val
                .trim_ascii()
                .iter()
                .copied()
                .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':'))
                .collect();
            if let Some(enc) = encoding_rs::Encoding::for_label(&label) {
                return Some(enc);
            }
        } else if name == b"http-equiv" && val.trim_ascii() == b"content-type" {
            http_equiv_ct = true;
        } else if name == b"content" {
            content_val = Some(val);
        }
    }
    if http_equiv_ct {
        return content_val.and_then(extract_charset_param);
    }
    None
}

fn sniff_charset(bytes: &[u8]) -> Option<&'static encoding_rs::Encoding> {
    let mut head = bytes[..bytes.len().min(1024)].to_vec();
    rc_native::ascii_lower_in_place(&mut head);
    let mut rest = head.as_slice();
    while let Some(i) = rest.iter().position(|&b| b == b'<') {
        rest = &rest[i + 1..];
        if rest.starts_with(b"!--") {
            let end = rest.windows(3).position(|w| w == b"-->")?;
            rest = &rest[end + 3..];
            continue;
        }
        let end = rest.iter().position(|&b| b == b'>')?;
        let tag = &rest[..end];
        rest = &rest[end + 1..];
        let name = tag
            .split(|b| b.is_ascii_whitespace() || *b == b'/')
            .next()?;
        if matches!(name, b"body" | b"/head" | b"p") {
            break;
        }
        if matches!(name, b"script" | b"style" | b"title" | b"textarea") {
            let end = rest
                .windows(name.len() + 2)
                .position(|w| w.starts_with(b"</") && &w[2..] == name)?;
            rest = &rest[end + name.len() + 2..];
            continue;
        }
        if name != b"meta" {
            continue;
        }
        if let Some(enc) = sniff_meta_attrs(tag) {
            return Some(enc);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn robots_product_token_comes_from_the_configured_agent() {
        assert_eq!(product_token("rustcrawl/2026.12.28"), "rustcrawl");
        assert_eq!(product_token("MyBot"), "MyBot");
        assert_eq!(product_token("/1.0"), "1.0");
        assert_eq!(product_token(""), "rustcrawl");
        // A group scoped to the configured token must win over the wildcard group.
        let rules = "User-agent: *\nDisallow: /\nUser-agent: mybot\nDisallow:";
        assert!(Robots::parse(rules, product_token("MyBot/2")).is_allowed("/page"));
        assert!(!Robots::parse(rules, product_token("rustcrawl/1")).is_allowed("/page"));
    }

    #[test]
    fn charset_examples_do_not_recode_content() {
        for (media, body) in [
            (
                "application/json",
                r#"{"example":"charset=windows-1252 日本語"}"#,
            ),
            ("text/plain", "<meta charset=windows-1252> 日本語"),
            (
                "text/html",
                "<!--<meta charset=windows-1252>--><p>charset=windows-1252 日本語",
            ),
            (
                "text/html",
                r#"<meta name="description" content="Fix charset=windows-1252 bugs"><meta charset="utf-8"><p>日本語</p>"#,
            ),
        ] {
            assert_eq!(decode_body(body.as_bytes(), media), body);
        }
        let (sjis, _, _) = encoding_rs::SHIFT_JIS
            .encode(r#"<meta http-equiv="Content-Type" content="charset=shift_jis"><p>日本語</p>"#);
        assert!(decode_body(&sjis, "text/html").contains("日本語"));
    }

    #[test]
    fn blocks_reserved_addresses() {
        for bad in [
            "http://127.0.0.1/",
            "http://localhost/",
            "http://10.1.2.3/",
            "http://192.168.0.1/",
            "http://169.254.169.254/",
            "http://[::1]/",
            "http://[::127.0.0.1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[64:ff9b::10.0.0.1]/",
            "http://[64:ff9b:1::10.0.0.1]/",
            "http://[2002:c0a8:0001::]/",
            "http://[2001:20::1]/",
            "http://[3fff::1]/",
            "http://[5f00::1]/",
            "ftp://example.com/",
        ] {
            assert!(
                validate_public_url(bad).is_err(),
                "expected block for {bad}"
            );
        }
        assert!(validate_public_url("https://93.184.216.34/").is_ok());
    }

    #[test]
    fn cidr_allowlist_permits_fake_ip_range() {
        let fake_ip: IpNet = "198.18.0.0/15".parse().unwrap();
        assert!(fake_ip.contains("198.18.0.1".parse().unwrap()));
        assert!(fake_ip.contains("198.19.255.254".parse().unwrap()));
        assert!(!fake_ip.contains("198.20.0.1".parse().unwrap()));
        assert!(!fake_ip.contains("127.0.0.1".parse().unwrap()));

        assert!(validate_public_url("http://198.18.0.42/").is_err());
        assert!(validate_public_url_with_cidrs("http://198.18.0.42/", &[fake_ip]).is_ok());
        assert!(validate_public_url_with_cidrs("http://127.0.0.1/", &[fake_ip]).is_err());
    }

    #[test]
    fn allow_private_proxy_requires_configured_proxy() {
        if has_env_proxy() {
            return;
        }
        let err = FetchClient::new(FetchConfig {
            allow_private_proxy: true,
            ..Default::default()
        })
        .err()
        .expect("expected startup error when no proxy is configured");
        assert_eq!(err.code(), crate::error::ErrorCode::InvalidInput);
    }

    #[test]
    fn allow_private_proxy_with_explicit_proxy_builds() {
        let client = FetchClient::new(FetchConfig {
            proxy: Some("http://127.0.0.1:8080".into()),
            allow_private_proxy: true,
            ..Default::default()
        });
        assert!(client.is_ok());
    }

    #[tokio::test]
    async fn allow_private_proxy_routes_through_local_http_proxy() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.starts_with("GET http://example.invalid/hello HTTP/1.1"));
            let body = "<html><body><h1>Proxied OK</h1></body></html>";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let client = FetchClient::new(FetchConfig {
            proxy: Some(format!("http://{proxy_addr}")),
            allow_private_proxy: true,
            respect_robots: false,
            ..Default::default()
        })
        .unwrap();
        let resp = client
            .get(
                "http://example.invalid/hello",
                &FetchHeaders::default(),
                Some(false),
                None,
            )
            .await
            .unwrap();
        assert_eq!(resp.status, 200);
        match resp.payload {
            Payload::Html { body, .. } => assert!(body.contains("Proxied OK")),
            other => panic!("expected html payload, got {other:?}"),
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn allow_cidr_permits_explicitly_trusted_loopback() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = sock.read(&mut buf).await.unwrap();
            let body = "<html><body><p>CIDR OK</p></body></html>";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let url = format!("http://{addr}/page");
        let strict = FetchClient::new(FetchConfig {
            respect_robots: false,
            ..Default::default()
        })
        .unwrap();
        assert!(
            strict
                .get(&url, &FetchHeaders::default(), Some(false), None)
                .await
                .is_err()
        );

        let allowed = FetchClient::new(FetchConfig {
            allowed_cidrs: vec!["127.0.0.0/8".parse().unwrap()],
            respect_robots: false,
            ..Default::default()
        })
        .unwrap();
        let resp = allowed
            .get(&url, &FetchHeaders::default(), Some(false), None)
            .await
            .unwrap();
        assert_eq!(resp.status, 200);
        match resp.payload {
            Payload::Html { body, .. } => assert!(body.contains("CIDR OK")),
            other => panic!("expected html payload, got {other:?}"),
        }
        server.await.unwrap();
    }

    async fn serve_raw(response: Vec<u8>, stall: bool) -> Url {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            assert!(sock.read(&mut [0; 2048]).await.unwrap() > 0);
            sock.write_all(&response).await.unwrap();
            if stall {
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
        url
    }
    fn local_client() -> FetchClient {
        FetchClient::new(FetchConfig {
            allow_private_for_tests: true,
            respect_robots: false,
            ..Default::default()
        })
        .unwrap()
    }
    #[tokio::test]
    async fn absent_content_type_sniffs_shift_jis() {
        let url = serve_raw(
            b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n<meta charset=\"shift_jis\">\x82\xa0"
                .to_vec(),
            false,
        )
        .await;
        let r = local_client()
            .get(url.as_str(), &FetchHeaders::default(), None, None)
            .await
            .unwrap();
        assert!(matches!(r.payload,Payload::Html{body,..} if body.ends_with('あ')));
        assert_eq!(
            decode_body(b"\xef\xbb\xbfabc", "text/html; charset=shift_jis"),
            "abc"
        );
    }
    #[test]
    fn owned_decode_matches_borrowed_decode() {
        let cases: [&[u8]; 5] = [
            b"plain \xe3\x81\x82",
            b"\xef\xbb\xbfbom",
            b"\xff\xfea\x00",
            b"bad \xff utf8",
            b"\x82\xa0",
        ];
        for bytes in cases {
            for ct in ["text/html", "text/html; charset=shift_jis"] {
                assert_eq!(
                    decode_body_owned(bytes.to_vec(), ct),
                    decode_body(bytes, ct)
                );
            }
        }
    }

    #[test]
    fn dns_cache_stays_bounded() {
        let cache = DnsCache::default();
        for i in 0..=MAX_DNS_ENTRIES {
            cache.put(i.to_string(), Vec::new());
        }
        assert_eq!(cache.0.lock().unwrap().len(), MAX_DNS_ENTRIES);
        assert!(cache.get(&MAX_DNS_ENTRIES.to_string()).is_some());
    }

    #[tokio::test]
    async fn oversized_robots_keeps_only_prefix() {
        let body = format!(
            "User-agent: *\nDisallow: /private\n#{}\nDisallow: /after",
            "a".repeat(ROBOTS_CAP)
        );
        let url = serve_raw(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .into_bytes(),
            false,
        )
        .await;
        let robots = local_client().robots_for(&url).await;
        assert!(!robots.is_allowed("/private"));
        assert!(robots.is_allowed("/after"));
    }
    #[tokio::test]
    async fn read_failures_are_distinct_from_size_limits() {
        for (len, stall) in [(100, false), (100, true), (999999999, false)] {
            let url = serve_raw(
                format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\n\r\nabc").into_bytes(),
                stall,
            )
            .await;
            let err = local_client()
                .get(
                    url.as_str(),
                    &FetchHeaders::default(),
                    None,
                    Some(Duration::from_millis(300)),
                )
                .await
                .unwrap_err();
            assert!(matches!(
                (len, stall, err),
                (100, true, Error::Timeout(_))
                    | (100, false, Error::Network(_))
                    | (_, false, Error::BodyLimit(_))
            ));
        }
    }
    #[test]
    fn cache_hit_refreshes_eviction_order() {
        let mut lru = RobotsLru::new();
        for i in 0..MAX_ROBOTS_HOSTS {
            lru.put(i.to_string(), Arc::default(), ROBOTS_TTL);
        }
        assert!(lru.get("0").is_some());
        lru.put("extra".into(), Arc::default(), ROBOTS_TTL);
        assert!(lru.get("0").is_some() && lru.get("1").is_none());
    }
    #[tokio::test]
    async fn poisoned_robots_cache_recovers() {
        let client = local_client();
        let cache = client.robots.clone();
        let _ = std::thread::spawn(move || {
            let _guard = cache.lock().unwrap();
            panic!("poison");
        })
        .join();
        let url = serve_raw(
            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_vec(),
            false,
        )
        .await;
        let first = client.robots_for(&url).await;
        assert!(first.is_allowed("/") && Arc::ptr_eq(&first, &client.robots_for(&url).await));
    }

    fn retry_after_of(value: &str) -> Option<Duration> {
        let mut hdrs = HeaderMap::new();
        hdrs.insert(header::RETRY_AFTER, value.parse().unwrap());
        retry_after(&hdrs)
    }

    #[test]
    fn retry_after_accepts_seconds_and_http_dates() {
        assert_eq!(retry_after_of("7"), Some(Duration::from_secs(7)));
        assert_eq!(
            retry_after_of("Wed, 21 Oct 2015 07:28:00 GMT"),
            Some(Duration::ZERO)
        );
        let soon = (chrono::Utc::now() + chrono::TimeDelta::seconds(10))
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        let delay = retry_after_of(&soon).unwrap().as_secs();
        assert!((8..=10).contains(&delay), "{delay}");
        assert_eq!(retry_after_of("soon"), None);
    }

    /// Serves one canned response per connection; an empty one closes unanswered.
    async fn serve_sequence(responses: Vec<&'static str>) -> (String, Arc<AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let n = counter.fetch_add(1, Ordering::SeqCst);
                let _ = sock.read(&mut [0; 2048]).await;
                let response = responses[n.min(responses.len() - 1)];
                let _ = sock.write_all(response.as_bytes()).await;
            }
        });
        (url, hits)
    }

    const OK: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
    const BUSY: &str = "HTTP/1.1 503 Busy\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

    async fn fetch(url: &str) -> Result<Response> {
        local_client()
            .get(url, &FetchHeaders::default(), None, None)
            .await
    }

    #[tokio::test]
    async fn retries_transient_statuses_and_dropped_connections_twice() {
        for responses in [vec![BUSY, BUSY, OK], vec!["", "", OK]] {
            let (url, hits) = serve_sequence(responses).await;
            assert_eq!(fetch(&url).await.unwrap().status, 200);
            assert_eq!(hits.load(Ordering::SeqCst), 3);
        }
        let (url, hits) = serve_sequence(vec![BUSY]).await;
        assert!(matches!(
            fetch(&url).await.unwrap_err(),
            Error::UpstreamStatus { status: 503, .. }
        ));
        assert_eq!(hits.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn long_or_over_budget_retry_after_is_not_retried() {
        for (delay, timeout) in [("60", 10_000), ("5", 500)] {
            let response =
                format!("HTTP/1.1 429 Slow\r\nRetry-After: {delay}\r\nContent-Length: 0\r\n\r\n");
            let (url, hits) = serve_sequence(vec![response.leak()]).await;
            let err = local_client()
                .get(
                    &url,
                    &FetchHeaders::default(),
                    None,
                    Some(Duration::from_millis(timeout)),
                )
                .await
                .unwrap_err();
            assert!(matches!(err, Error::UpstreamStatus { status: 429, .. }));
            assert_eq!(hits.load(Ordering::SeqCst), 1);
        }
    }

    async fn slow_robots() -> (Url, Arc<AtomicUsize>) {
        use axum::{Router, routing::get};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let app = Router::new().route(
            "/robots.txt",
            get(move || async move {
                counter.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(200)).await;
                "User-agent: *\nDisallow: /private\n"
            }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url, hits)
    }

    #[tokio::test]
    async fn concurrent_robots_lookups_share_one_fetch() {
        let (url, hits) = slow_robots().await;
        let client = local_client();
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..16 {
            let (client, url) = (client.clone(), url.clone());
            tasks.spawn(async move { client.robots_for(&url).await });
        }
        let all = tasks.join_all().await;
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(all.iter().all(|r| Arc::ptr_eq(r, &all[0])));
        assert!(!all[0].is_allowed("/private"));
        assert!(client.robots.lock().unwrap().pending.is_empty());
    }

    #[tokio::test]
    async fn cancelled_robots_flight_hands_over_and_cleans_up() {
        let (url, _hits) = slow_robots().await;
        let client = local_client();
        let spawn = || {
            let (client, url) = (client.clone(), url.clone());
            tokio::spawn(async move { client.robots_for(&url).await })
        };
        let leader = spawn();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let follower = spawn();
        tokio::time::sleep(Duration::from_millis(20)).await;
        leader.abort();
        let robots = tokio::time::timeout(Duration::from_secs(3), follower)
            .await
            .unwrap()
            .unwrap();
        assert!(!robots.is_allowed("/private"));

        let other = local_client();
        let lookup = tokio::time::timeout(Duration::from_millis(50), other.robots_for(&url)).await;
        assert!(lookup.is_err());
        assert!(other.robots.lock().unwrap().pending.is_empty());
    }
}
