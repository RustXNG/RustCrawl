//! Priority frontier crawler with per-host Crawl-delay, SimHash64 dedup, and live streaming.

use std::cmp::Ordering;
use std::collections::{BTreeSet, BinaryHeap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use url::Url;

use crate::doc::{
    Document, ExtractMode, ParseOpts, parse_html_document, render_text_document_with_chunks,
};
use crate::error::{Error, Result};
use crate::net::{FetchClient, FetchHeaders, Payload};
use crate::sitemap::{DiscoverOpts, DiscoverySource, discover_site};
use crate::url_norm::{normalize, path_and_query, same_or_subdomain, same_origin};

pub const MAX_PAGES: usize = 500;
pub const MAX_DEPTH: usize = 8;
const MAX_PATTERNS: usize = 16;

#[derive(Debug, Clone)]
pub struct CrawlOpts {
    pub pages: usize,
    pub depth: usize,
    pub concurrency: usize,
    pub deadline: Duration,
    pub mode: ExtractMode,
    pub only_main: bool,
    pub chunks: bool,
    pub max_bytes: usize,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub allow_subdomains: bool,
    pub allow_external: bool,
    pub follow_seed_redirect: bool,
    pub use_sitemaps: bool,
    pub dedupe_simhash: bool,
    pub simhash_threshold: u32,
    pub respect_robots: Option<bool>,
}

impl Default for CrawlOpts {
    fn default() -> Self {
        Self {
            pages: 25,
            depth: 2,
            concurrency: 8,
            deadline: Duration::from_secs(120),
            mode: ExtractMode::Markdown,
            only_main: true,
            chunks: false,
            max_bytes: 512 * 1024,
            include: Vec::new(),
            exclude: Vec::new(),
            allow_subdomains: false,
            allow_external: false,
            follow_seed_redirect: false,
            use_sitemaps: true,
            dedupe_simhash: true,
            simhash_threshold: 3,
            respect_robots: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum PageResult {
    Ok {
        depth: usize,
        elapsed_ms: u64,
        doc: Box<Document>,
    },
    Duplicate {
        url: String,
        depth: usize,
        simhash64: String,
    },
    Error {
        url: String,
        depth: usize,
        code: String,
        message: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrawlSummary {
    pub seed: String,
    pub discovered: usize,
    pub fetched: usize,
    pub duplicates: usize,
    pub errors: usize,
    pub truncated: bool,
    pub elapsed_ms: u64,
}

#[derive(Eq, PartialEq)]
struct Entry {
    priority: u32,
    depth: usize,
    url: String,
}

impl Ord for Entry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.priority
            .cmp(&other.priority)
            .then_with(|| other.depth.cmp(&self.depth))
            .then_with(|| other.url.cmp(&self.url))
    }
}

impl PartialOrd for Entry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn compile_patterns(raw: &[String]) -> Result<Vec<Regex>> {
    if raw.len() > MAX_PATTERNS {
        return Err(Error::InvalidInput(format!(
            "at most {MAX_PATTERNS} include/exclude patterns allowed"
        )));
    }
    let mut out = Vec::with_capacity(raw.len());
    for p in raw {
        let t = p.trim();
        if t.is_empty() {
            continue;
        }
        let re = regex::RegexBuilder::new(t)
            .size_limit(256 * 1024)
            .build()
            .map_err(|e| Error::InvalidInput(format!("invalid regex {t:?}: {e}")))?;
        out.push(re);
    }
    Ok(out)
}

/// Validates crawl pattern limits and regex syntax before scheduling work.
pub fn validate_crawl_opts(opts: &CrawlOpts) -> Result<()> {
    compile_patterns(&opts.include)?;
    compile_patterns(&opts.exclude)?;
    Ok(())
}

fn origin_allowed(
    scope_url: &Url,
    cand: &Url,
    allow_subdomains: bool,
    allow_external: bool,
) -> bool {
    if allow_external {
        true
    } else if allow_subdomains {
        same_or_subdomain(scope_url, cand)
    } else {
        same_origin(scope_url, cand)
    }
}

/// Crawls `seed`, streaming every [`PageResult`] immediately to `tx`.
pub async fn run_crawl(
    client: &FetchClient,
    seed: &str,
    opts: &CrawlOpts,
    cancel: Arc<AtomicBool>,
    tx: mpsc::Sender<PageResult>,
) -> Result<CrawlSummary> {
    let started = Instant::now();
    let deadline = started + opts.deadline;
    let norm_seed =
        normalize(seed).ok_or_else(|| Error::InvalidInput("invalid HTTP(S) seed URL".into()))?;
    let mut scope_url =
        Url::parse(&norm_seed).map_err(|_| Error::InvalidInput("invalid seed".into()))?;
    let include_re = compile_patterns(&opts.include)?;
    let exclude_re = compile_patterns(&opts.exclude)?;
    let limit = opts.pages.clamp(1, MAX_PAGES);
    let max_depth = opts.depth.min(MAX_DEPTH);
    let concurrency = opts.concurrency.clamp(1, 32);

    let url_in_scope = |scope: &Url, u: &Url| -> bool {
        if !origin_allowed(scope, u, opts.allow_subdomains, opts.allow_external) {
            return false;
        }
        if include_re.is_empty() && exclude_re.is_empty() {
            return true;
        }
        let pq = path_and_query(u);
        if exclude_re.iter().any(|r| r.is_match(&pq)) {
            return false;
        }
        include_re.is_empty() || include_re.iter().any(|r| r.is_match(&pq))
    };
    let in_scope =
        |scope: &Url, cand: &str| Url::parse(cand).is_ok_and(|u| url_in_scope(scope, &u));

    let mut frontier = BinaryHeap::new();
    frontier.push(Entry {
        priority: 10_000,
        depth: 0,
        url: norm_seed.clone(),
    });
    let mut seen: BTreeSet<String> = BTreeSet::from([norm_seed.clone()]);
    let mut hashes: Vec<u64> = Vec::new();
    let next_allowed = Arc::new(std::sync::Mutex::new(HashMap::<String, Instant>::new()));
    let mut canonical_urls = BTreeSet::new();
    let (mut fetched, mut duplicates, mut errors, mut scheduled) = (0usize, 0usize, 0usize, 0usize);
    let mut truncated = false;

    let stopped = async {
        let cancelled = async {
            while !cancel.load(AtomicOrdering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        };
        tokio::select! {
            _ = cancelled => {},
            _ = tx.closed() => {},
            _ = tokio::time::sleep_until(deadline.into()) => {},
        }
    };
    tokio::pin!(stopped);

    if opts.use_sitemaps && max_depth > 0 && limit > 1 {
        let d_opts = DiscoverOpts {
            limit: (limit * 4).min(2_000),
            filter: None,
            include_subdomains: opts.allow_subdomains,
            skip_sitemaps: false,
            // Seed links flow through normal page extraction so nofollow and single-fetch rules apply.
            skip_seed_links: true,
            respect_robots: opts.respect_robots,
        };
        let report = tokio::select! {
            biased;
            _ = &mut stopped => {
                truncated = true;
                None
            }
            result = tokio::time::timeout(Duration::from_secs(15),
                discover_site(client, &norm_seed, &d_opts)) => result.ok().and_then(Result::ok),
        };
        if let Some(report) = report {
            for item in report.urls {
                if matches!(
                    item.source,
                    DiscoverySource::Sitemap | DiscoverySource::SitemapIndex
                ) && !seen.contains(&item.url)
                    && in_scope(&scope_url, &item.url)
                {
                    seen.insert(item.url.clone());
                    frontier.push(Entry {
                        priority: 5_000,
                        depth: 1,
                        url: item.url,
                    });
                }
            }
        }
    }

    let task_opts = Arc::new(opts.clone());
    let mut tasks = JoinSet::new();
    while !truncated {
        if cancel.load(AtomicOrdering::Relaxed) || tx.is_closed() || Instant::now() >= deadline {
            truncated = true;
            break;
        }
        while tasks.len() < concurrency
            && scheduled < limit
            && let Some(item) = frontier.pop()
        {
            if canonical_urls.contains(&item.url) {
                continue;
            }
            scheduled += 1;
            let client = client.clone();
            let opts = Arc::clone(&task_opts);
            let slots = next_allowed.clone();
            tasks.spawn(async move {
                if let Ok(url) = Url::parse(&item.url)
                    && let Some(host) = url.host_str()
                    && let Some(delay) = client.robots_for(&url).await.crawl_delay()
                    && !delay.is_zero()
                {
                    let start = {
                        let mut hosts = slots.lock().unwrap_or_else(|e| e.into_inner());
                        let now = Instant::now();
                        let slot = hosts.entry(host.to_owned()).or_insert(now);
                        let start = (*slot).max(now);
                        *slot = start + delay;
                        start
                    };
                    tokio::time::sleep_until(start.into()).await;
                }
                fetch_one(&client, &item.url, item.depth, &opts).await
            });
            // A seed redirect can invalidate the queued sitemap URLs.
            if scheduled == 1 && task_opts.follow_seed_redirect && !task_opts.allow_external {
                break;
            }
        }
        if tasks.is_empty() {
            break;
        }
        // Reserve before counting the result. A stalled receiver must not defeat the deadline.
        let joined = tokio::select! {
            _ = &mut stopped => None,
            result = async {
                let page = tasks.join_next().await?;
                Some((page, tx.reserve().await.ok()?))
            } => result,
        };
        let Some((result, mut permit)) = joined else {
            truncated = true;
            break;
        };
        // A panicked or cancelled task costs one page, never the whole crawl.
        let page = match result {
            Ok(page) => page,
            Err(err) => {
                errors += 1;
                tracing::warn!("crawl task failed: {err}");
                continue;
            }
        };
        match page {
            PageResult::Ok {
                depth,
                elapsed_ms,
                doc,
            } => {
                // Handle redirected final URLs that escaped crawl scope.
                let mut follow_allowed = true;
                if depth == 0 {
                    if let Ok(final_url) = Url::parse(&doc.url)
                        && !origin_allowed(
                            &scope_url,
                            &final_url,
                            opts.allow_subdomains,
                            opts.allow_external,
                        )
                    {
                        if opts.follow_seed_redirect {
                            scope_url = final_url;
                            frontier.retain(|entry| in_scope(&scope_url, &entry.url));
                        } else {
                            follow_allowed = false;
                            errors += 1;
                            permit.send(PageResult::Error {
                                url: doc.url.clone(),
                                depth: 0,
                                code: "redirect_out_of_scope".into(),
                                message: format!(
                                    "seed redirected outside crawl scope from {} to {}",
                                    scope_url.origin().ascii_serialization(),
                                    final_url.origin().ascii_serialization()
                                ),
                            });
                            // The seed also emits its document after the redirect error.
                            let next = tokio::select! {
                                _ = &mut stopped => None,
                                slot = tx.reserve() => slot.ok(),
                            };
                            let Some(slot) = next else {
                                truncated = true;
                                break;
                            };
                            permit = slot;
                        }
                    }
                } else if !in_scope(&scope_url, &doc.url) {
                    errors += 1;
                    permit.send(PageResult::Error {
                        url: doc.url,
                        depth,
                        code: "redirect_out_of_scope".into(),
                        message: "page redirected outside crawl scope".into(),
                    });
                    continue;
                }
                seen.insert(doc.url.clone());
                if let Some(canonical) = doc.meta.canonical.as_deref().and_then(normalize)
                    && let Ok(target) = Url::parse(&canonical)
                    && url_in_scope(&scope_url, &target)
                    && let Ok(page) = Url::parse(&doc.url)
                    && same_origin(&page, &target)
                {
                    seen.insert(canonical.clone());
                    canonical_urls.insert(canonical);
                }
                let sh = if opts.dedupe_simhash && doc.content.len() >= 64 {
                    u64::from_str_radix(&doc.simhash64, 16).ok()
                } else {
                    None
                };
                let is_dup = depth > 0
                    && sh.is_some_and(|v| {
                        hashes
                            .iter()
                            .any(|&p| rc_native::hamming64(p, v) <= opts.simhash_threshold)
                    });
                if is_dup {
                    duplicates += 1;
                    permit.send(PageResult::Duplicate {
                        url: doc.url,
                        depth,
                        simhash64: doc.simhash64,
                    });
                } else {
                    if let Some(v) = sh {
                        hashes.push(v);
                    }
                    fetched += 1;
                    if follow_allowed && depth < max_depth {
                        for next in &doc.follow_links {
                            if seen.len() >= 10_000 {
                                break;
                            }
                            if !seen.contains(next) && in_scope(&scope_url, next) {
                                seen.insert(next.clone());
                                frontier.push(Entry {
                                    priority: 1_000u32.saturating_sub((depth as u32 + 1) * 50),
                                    depth: depth + 1,
                                    url: next.clone(),
                                });
                            }
                        }
                    }
                    permit.send(PageResult::Ok {
                        depth,
                        elapsed_ms,
                        doc,
                    });
                }
            }
            err @ PageResult::Error { .. } => {
                errors += 1;
                permit.send(err);
            }
            dup @ PageResult::Duplicate { .. } => {
                duplicates += 1;
                permit.send(dup);
            }
        }
    }

    if !frontier.is_empty() {
        truncated = true;
    }

    Ok(CrawlSummary {
        seed: norm_seed,
        discovered: seen.len(),
        fetched,
        duplicates,
        errors,
        truncated,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

async fn fetch_one(client: &FetchClient, url: &str, depth: usize, opts: &CrawlOpts) -> PageResult {
    let resp = match client
        .get(url, &FetchHeaders::default(), opts.respect_robots, None)
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return PageResult::Error {
                url: url.to_string(),
                depth,
                code: e.code().as_str().to_string(),
                message: e.to_string(),
            };
        }
    };
    let elapsed_ms = resp.elapsed_ms;
    match resp.payload {
        Payload::Html {
            body,
            content_type,
            x_robots,
            link,
        } => {
            let parse_mode = opts.mode;
            let final_url = resp.url.clone();
            let only_main = opts.only_main;
            let max_bytes = opts.max_bytes;
            let chunks = opts.chunks;
            let parsed = tokio::task::spawn_blocking(move || {
                parse_html_document(
                    &final_url,
                    &body,
                    ParseOpts {
                        mode: parse_mode,
                        only_main,
                        max_bytes,
                        include_chunks: chunks,
                        x_robots_tag: x_robots.as_deref(),
                        link_header: link.as_deref(),
                    },
                )
            })
            .await;
            match parsed {
                Ok(Ok(mut doc)) => {
                    doc.meta.status = Some(resp.status);
                    doc.meta.content_type = Some(content_type);
                    doc.meta.etag = resp.etag;
                    doc.meta.last_modified = resp.last_modified;
                    PageResult::Ok {
                        depth,
                        elapsed_ms,
                        doc: Box::new(doc),
                    }
                }
                Ok(Err(e)) => PageResult::Error {
                    url: resp.url,
                    depth,
                    code: "parse_limit".into(),
                    message: e.to_string(),
                },
                Err(_) => PageResult::Error {
                    url: resp.url,
                    depth,
                    code: "parse_limit".into(),
                    message: "parser task panicked".into(),
                },
            }
        }
        Payload::Text { body, content_type } => {
            let final_url = resp.url.clone();
            let max_bytes = opts.max_bytes;
            let chunks = opts.chunks;
            let parsed = tokio::task::spawn_blocking(move || {
                render_text_document_with_chunks(
                    &final_url,
                    &content_type,
                    &body,
                    max_bytes,
                    chunks,
                )
            })
            .await;
            let Ok(mut doc) = parsed else {
                return PageResult::Error {
                    url: resp.url,
                    depth,
                    code: "parse_limit".into(),
                    message: "text renderer task panicked".into(),
                };
            };
            doc.meta.status = Some(resp.status);
            doc.meta.etag = resp.etag;
            doc.meta.last_modified = resp.last_modified;
            PageResult::Ok {
                depth,
                elapsed_ms,
                doc: Box::new(doc),
            }
        }
        Payload::Binary {
            content_type,
            bytes,
        } if crate::pdf::is_pdf(&content_type, &bytes) => {
            match crate::pdf::extract_pdf_document(&resp.url, &bytes, opts.max_bytes, opts.chunks)
                .await
            {
                Ok(mut doc) => {
                    doc.meta.status = Some(resp.status);
                    doc.meta.etag = resp.etag;
                    doc.meta.last_modified = resp.last_modified;
                    PageResult::Ok {
                        depth,
                        elapsed_ms,
                        doc: Box::new(doc),
                    }
                }
                Err(e) => PageResult::Error {
                    url: resp.url,
                    depth,
                    code: e.code().as_str().to_string(),
                    message: e.to_string(),
                },
            }
        }
        _ => {
            let error = Error::UnsupportedMedia("binary response".into());
            PageResult::Error {
                url: resp.url,
                depth,
                code: "unsupported_media".into(),
                message: error.to_string(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::FetchConfig;
    use axum::{Router, response::Html, routing::get};

    async fn site(app: Router) -> (FetchClient, String) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let client = FetchClient::new(FetchConfig {
            allow_private_for_tests: true,
            ..Default::default()
        })
        .unwrap();
        (client, url)
    }

    #[tokio::test]
    async fn refills_before_slow_peer_and_keeps_short_pages() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let release = gate.clone();
        let app = Router::new()
            .route(
                "/",
                get(|| async { Html("<a href='/a'>A</a><a href='/b'>B</a><a href='/c'>C</a>") }),
            )
            .route(
                "/a",
                get(move || async move {
                    gate.notified().await;
                    Html("<p>tiny</p>")
                }),
            )
            .route("/b", get(|| async { Html("<p>tiny</p>") }))
            .route(
                "/c",
                get(move || async move {
                    release.notify_one();
                    Html("<p>tiny</p>")
                }),
            );
        let (client, url) = site(app).await;
        let opts = CrawlOpts {
            use_sitemaps: false,
            concurrency: 2,
            deadline: Duration::from_secs(3),
            ..Default::default()
        };
        let (tx, _rx) = mpsc::channel(8);
        let summary = run_crawl(&client, &url, &opts, Arc::default(), tx)
            .await
            .unwrap();
        assert_eq!(
            (summary.fetched, summary.duplicates, summary.errors),
            (4, 0, 0)
        );
    }

    #[tokio::test]
    async fn canonical_skips_queued_target_only_within_origin_and_scope() {
        let app=Router::new()
.route("/",get(||async{Html("<a href='/alias'>Alias</a><a href='/target'>Target</a><a href='/x'>X</a><a href='/y'>Y</a>")}))
.route("/alias",get(||async{Html("<head><link rel='canonical' href='/target#frag'></head><p>Alias</p>")}))
.route("/x",get(||async{Html("<head><link rel='canonical' href='https://other.invalid/'></head><p>X</p>")}))
.route("/y",get(||async{Html("<head><link rel='canonical' href='/excluded'></head><p>Y</p>")}));
        let (client, url) = site(app).await;
        let opts = CrawlOpts {
            use_sitemaps: false,
            concurrency: 1,
            allow_external: true,
            exclude: vec!["excluded".into()],
            ..Default::default()
        };
        let (tx, _rx) = mpsc::channel(8);
        let summary = run_crawl(&client, &url, &opts, Arc::default(), tx)
            .await
            .unwrap();
        assert_eq!(
            (summary.discovered, summary.fetched, summary.errors),
            (5, 4, 0)
        );
    }

    #[tokio::test]
    async fn full_output_channel_respects_deadline_and_cancel() {
        let app = Router::new()
            .route("/", get(|| async { Html("<a href='/next'>next</a>") }))
            .route("/next", get(|| async { Html("<p>done</p>") }));
        let (client, url) = site(app).await;
        for explicit in [false, true] {
            let opts = CrawlOpts {
                use_sitemaps: false,
                deadline: if explicit {
                    Duration::from_secs(20)
                } else {
                    Duration::from_millis(500)
                },
                ..Default::default()
            };
            let (tx, mut rx) = mpsc::channel(1);
            let cancel = Arc::new(AtomicBool::new(false));
            let crawl = run_crawl(&client, &url, &opts, cancel.clone(), tx);
            let stop = async {
                if explicit {
                    while rx.is_empty() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    cancel.store(true, AtomicOrdering::Relaxed);
                }
            };
            let summary = tokio::time::timeout(Duration::from_secs(2), async {
                tokio::join!(crawl, stop).0.unwrap()
            })
            .await
            .unwrap();
            assert!(summary.truncated);
            assert_eq!((summary.fetched, summary.errors), (1, 0));
            assert!(matches!(rx.try_recv(), Ok(PageResult::Ok { depth: 0, .. })));
            assert!(rx.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn cancellation_interrupts_sitemap_discovery() {
        let started = Arc::new(tokio::sync::Notify::new());
        let signal = started.clone();
        let app = Router::new().route(
            "/sitemap.xml",
            get(move || async move {
                signal.notify_one();
                std::future::pending::<String>().await
            }),
        );
        let (client, url) = site(app).await;
        let (tx, _rx) = mpsc::channel(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let opts = CrawlOpts::default();
        let summary = tokio::time::timeout(Duration::from_secs(2), async {
            let crawl = run_crawl(&client, &url, &opts, cancel.clone(), tx);
            tokio::join!(crawl, async {
                started.notified().await;
                cancel.store(true, AtomicOrdering::Relaxed);
            })
            .0
            .unwrap()
        })
        .await
        .unwrap();
        assert!(summary.truncated);
        assert_eq!((summary.fetched, summary.errors), (0, 0));
    }

    #[tokio::test]
    async fn host_delay_stops_at_deadline_or_cancel() {
        for explicit in [false, true] {
            let app = Router::new()
                .route(
                    "/robots.txt",
                    get(|| async { "User-agent: *\nCrawl-delay: 30\n" }),
                )
                .route("/", get(|| async { Html("<a href='/later'>next</a>") }));
            let (client, url) = site(app).await;
            let opts = CrawlOpts {
                use_sitemaps: false,
                deadline: if explicit {
                    Duration::from_secs(20)
                } else {
                    Duration::from_millis(500)
                },
                ..Default::default()
            };
            let (tx, mut rx) = mpsc::channel(8);
            let cancel = Arc::new(AtomicBool::new(false));
            let flag = cancel.clone();
            let task =
                tokio::spawn(
                    async move { run_crawl(&client, &url, &opts, flag, tx).await.unwrap() },
                );
            assert!(matches!(rx.recv().await, Some(PageResult::Ok { .. })));
            if explicit {
                tokio::time::sleep(Duration::from_millis(50)).await;
                cancel.store(true, AtomicOrdering::Relaxed);
            }
            let summary = tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap();
            assert!(summary.truncated);
            assert_eq!((summary.fetched, summary.errors), (1, 0));
        }
    }

    #[tokio::test]
    async fn simhash_starts_at_64_bytes() {
        let app = Router::new()
            .route(
                "/",
                get(|| async {
                    Html("<a href='/a'>A</a><a href='/b'>B</a><a href='/c'>C</a><a href='/d'>D</a>")
                }),
            )
            .route("/a", get(|| async { "a".repeat(63) }))
            .route("/b", get(|| async { "a".repeat(63) }))
            .route("/c", get(|| async { "a".repeat(64) }))
            .route("/d", get(|| async { "a".repeat(64) }));
        let (client, url) = site(app).await;
        let opts = CrawlOpts {
            use_sitemaps: false,
            simhash_threshold: 0,
            ..Default::default()
        };
        let (tx, _rx) = mpsc::channel(8);
        let summary = run_crawl(&client, &url, &opts, Arc::default(), tx)
            .await
            .unwrap();
        assert_eq!(
            (summary.fetched, summary.duplicates, summary.errors),
            (4, 1, 0)
        );
    }

    #[tokio::test]
    async fn binary_responses_report_unsupported_media() {
        let app = Router::new().route(
            "/",
            get(|| async { ([("content-type", "image/png")], "PNG") }),
        );
        let (client, url) = site(app).await;
        let opts = CrawlOpts {
            use_sitemaps: false,
            ..Default::default()
        };
        let (tx, mut rx) = mpsc::channel(8);
        run_crawl(&client, &url, &opts, Arc::default(), tx)
            .await
            .unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(PageResult::Error { code, .. }) if code == "unsupported_media"
        ));
    }

    #[tokio::test]
    async fn empty_sitemap_respects_nofollow_and_single_seed_fetch() {
        use std::sync::atomic::AtomicUsize;
        let a_hits = Arc::new(AtomicUsize::new(0));
        let b_hits = Arc::new(AtomicUsize::new(0));
        let a_c = a_hits.clone();
        let b_c = b_hits.clone();
        let app = Router::new()
            .route("/sitemap.xml", get(|| async { "<urlset></urlset>" }))
            .route(
                "/a",
                get(move || {
                    a_c.fetch_add(1, AtomicOrdering::Relaxed);
                    async { Html(r#"<h1>Home</h1><a rel="nofollow" href="/b">Read</a>"#) }
                }),
            )
            .route(
                "/meta",
                get(|| async {
                    Html(
                        r#"<head><meta name="robots" content="nofollow"></head><a href="/b">B</a>"#,
                    )
                }),
            )
            .route(
                "/b",
                get(move || {
                    b_c.fetch_add(1, AtomicOrdering::Relaxed);
                    async { Html("<p>B</p>") }
                }),
            );
        let (client, base) = site(app).await;
        let opts = CrawlOpts {
            pages: 3,
            depth: 1,
            use_sitemaps: true,
            ..Default::default()
        };
        for path in ["a", "meta"] {
            let (tx, _rx) = mpsc::channel(8);
            run_crawl(&client, &format!("{base}{path}"), &opts, Arc::default(), tx)
                .await
                .unwrap();
        }
        assert_eq!(a_hits.load(AtomicOrdering::Relaxed), 1);
        assert_eq!(b_hits.load(AtomicOrdering::Relaxed), 0);
    }

    #[tokio::test]
    async fn seed_redirect_out_of_scope_is_explicit_unless_opted_in() {
        use axum::response::Redirect;
        let target_app = Router::new()
            .route(
                "/a",
                get(|| async { Html(r#"<h1>A</h1><a href="/b">B</a>"#) }),
            )
            .route("/b", get(|| async { Html("<h1>B</h1><p>Done</p>") }));
        let (_c2, target_base) = site(target_app).await;
        let target_a = format!("{target_base}a");
        let old_hit = Arc::new(AtomicBool::new(false));
        let hit = old_hit.clone();
        let src_app = Router::new()
            .route("/", get(|| async { Html("<a href='/redir'>Next</a>") }))
            .route(
                "/sitemap.xml",
                get(|headers: axum::http::HeaderMap| async move {
                    let host = headers["host"].to_str().unwrap();
                    format!("<urlset><url><loc>http://{host}/old</loc></url></urlset>")
                }),
            )
            .route(
                "/old",
                get(move || async move {
                    hit.store(true, AtomicOrdering::Relaxed);
                    Html("<p>Old</p>")
                }),
            )
            .route(
                "/redir",
                get(move || {
                    let loc = target_a.clone();
                    async move { Redirect::permanent(&loc) }
                }),
            );
        let (client, src_base) = site(src_app).await;
        let (tx, mut rx) = mpsc::channel(8);
        let summary = run_crawl(
            &client,
            &src_base,
            &CrawlOpts {
                use_sitemaps: false,
                depth: 1,
                ..Default::default()
            },
            Arc::default(),
            tx,
        )
        .await
        .unwrap();
        assert_eq!((summary.fetched, summary.errors), (1, 1));
        assert!(matches!(rx.recv().await, Some(PageResult::Ok { doc, .. })
            if doc.follow_links == [format!("{src_base}redir")]));
        assert!(
            matches!(rx.recv().await, Some(PageResult::Error { depth: 1, code, .. })
            if code == "redirect_out_of_scope")
        );

        let (tx, mut rx) = mpsc::channel(8);
        let summary = run_crawl(
            &client,
            &format!("{src_base}redir"),
            &CrawlOpts {
                use_sitemaps: false,
                pages: 5,
                depth: 1,
                ..Default::default()
            },
            Arc::default(),
            tx,
        )
        .await
        .unwrap();
        assert_eq!((summary.fetched, summary.errors), (1, 1));
        assert!(matches!(
            rx.recv().await,
            Some(PageResult::Error { code, .. }) if code == "redirect_out_of_scope"
        ));
        assert!(matches!(
            rx.recv().await,
            Some(PageResult::Ok { depth: 0, .. })
        ));

        let (tx, _rx) = mpsc::channel(8);
        let summary = run_crawl(
            &client,
            &format!("{src_base}redir"),
            &CrawlOpts {
                use_sitemaps: true,
                pages: 2,
                depth: 1,
                follow_seed_redirect: true,
                ..Default::default()
            },
            Arc::default(),
            tx,
        )
        .await
        .unwrap();
        assert_eq!((summary.fetched, summary.errors), (2, 0));
        assert!(!old_hit.load(AtomicOrdering::Relaxed));
        assert!(summary.discovered >= 4);
    }

    #[tokio::test]
    async fn text_mode_keeps_plain_text_at_every_depth_and_snake_case_error_codes() {
        let app = Router::new()
            .route(
                "/a",
                get(|| async { Html(r#"<h1>First</h1><a href="/b">Next</a>"#) }),
            )
            .route(
                "/b",
                get(|| async { Html("<h1>Second</h1><p>Details</p>") }),
            );
        let (client, base) = site(app).await;
        let (tx, mut rx) = mpsc::channel(8);
        let summary = run_crawl(
            &client,
            &format!("{base}a"),
            &CrawlOpts {
                use_sitemaps: false,
                pages: 5,
                depth: 1,
                mode: ExtractMode::Text,
                ..Default::default()
            },
            Arc::default(),
            tx,
        )
        .await
        .unwrap();
        assert_eq!(summary.fetched, 2);
        while let Some(ev) = rx.recv().await {
            if let PageResult::Ok { doc, .. } = ev {
                assert!(
                    !doc.content.contains("# "),
                    "markdown leaked: {:?}",
                    doc.content
                );
                assert!(
                    !doc.content.contains("](/b)"),
                    "markdown link leaked: {:?}",
                    doc.content
                );
            }
        }

        let (tx, mut rx) = mpsc::channel(8);
        run_crawl(
            &client,
            &format!("{base}missing"),
            &CrawlOpts {
                use_sitemaps: false,
                depth: 0,
                ..Default::default()
            },
            Arc::default(),
            tx,
        )
        .await
        .unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(PageResult::Error { code, .. }) if code == "upstream_status"
        ));
    }
}
