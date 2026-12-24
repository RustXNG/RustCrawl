//! Priority frontier crawler with per-host Crawl-delay, SimHash64 dedup, and live streaming.

use std::cmp::Ordering;
use std::collections::{BTreeSet, BinaryHeap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::time::{Duration, Instant};

use futures::stream::{FuturesUnordered, StreamExt};
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use url::Url;

use crate::doc::{Document, ExtractMode, ParseOpts, parse_html_document, render_text_document};
use crate::error::{Error, Result};
use crate::net::{FetchClient, FetchHeaders, Payload};
use crate::sitemap::{DiscoverOpts, discover_site};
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
    let seed_url =
        Url::parse(&norm_seed).map_err(|_| Error::InvalidInput("invalid seed".into()))?;
    let include_re = compile_patterns(&opts.include)?;
    let exclude_re = compile_patterns(&opts.exclude)?;
    let limit = opts.pages.clamp(1, MAX_PAGES);
    let max_depth = opts.depth.min(MAX_DEPTH);
    let concurrency = opts.concurrency.clamp(1, 32);

    let in_scope = |cand: &str| -> bool {
        let Ok(u) = Url::parse(cand) else {
            return false;
        };
        if !opts.allow_external {
            if opts.allow_subdomains {
                if !same_or_subdomain(&seed_url, &u) {
                    return false;
                }
            } else if !same_origin(&seed_url, &u) {
                return false;
            }
        }
        let pq = path_and_query(&u);
        if exclude_re.iter().any(|r| r.is_match(&pq)) {
            return false;
        }
        include_re.is_empty() || include_re.iter().any(|r| r.is_match(&pq))
    };

    let mut frontier = BinaryHeap::new();
    frontier.push(Entry {
        priority: 10_000,
        depth: 0,
        url: norm_seed.clone(),
    });
    let mut seen: BTreeSet<String> = BTreeSet::from([norm_seed.clone()]);
    let mut hashes: Vec<u64> = Vec::new();
    let mut next_allowed: HashMap<String, Instant> = HashMap::new();
    let (mut fetched, mut duplicates, mut errors, mut scheduled) = (0usize, 0usize, 0usize, 0usize);
    let mut truncated = false;

    if opts.use_sitemaps && max_depth > 0 {
        let d_opts = DiscoverOpts {
            limit: (limit * 4).min(2_000),
            filter: None,
            include_subdomains: opts.allow_subdomains,
            skip_sitemaps: false,
            respect_robots: opts.respect_robots,
        };
        let rem = deadline.saturating_duration_since(Instant::now());
        if !rem.is_zero()
            && !cancel.load(AtomicOrdering::Relaxed)
            && let Ok(Ok(report)) = tokio::time::timeout(
                rem.min(Duration::from_secs(15)),
                discover_site(client, &norm_seed, &d_opts),
            )
            .await
        {
            for item in report.urls {
                if in_scope(&item.url) && seen.insert(item.url.clone()) {
                    frontier.push(Entry {
                        priority: 5_000,
                        depth: 1,
                        url: item.url,
                    });
                }
            }
        }
    }

    while !frontier.is_empty() && scheduled < limit && Instant::now() < deadline {
        if cancel.load(AtomicOrdering::Relaxed) || tx.is_closed() {
            truncated = true;
            break;
        }
        let batch_cap = concurrency.min(limit - scheduled);
        let mut batch = Vec::with_capacity(batch_cap);
        while batch.len() < batch_cap
            && let Some(item) = frontier.pop()
        {
            batch.push(item);
        }
        scheduled += batch.len();

        let mut futs = FuturesUnordered::new();
        for item in batch {
            // Reserve per-host dispatch slot before spawning so concurrent items cannot bypass Crawl-delay.
            let mut wait_for = Duration::ZERO;
            if let Ok(u) = Url::parse(&item.url)
                && let Some(host) = u.host_str()
            {
                let delay = client
                    .robots_for(&u)
                    .await
                    .crawl_delay()
                    .unwrap_or(Duration::ZERO);
                if !delay.is_zero() {
                    let now = Instant::now();
                    let slot = next_allowed.entry(host.to_string()).or_insert(now);
                    if *slot > now {
                        wait_for = *slot - now;
                        *slot += delay;
                    } else {
                        *slot = now + delay;
                    }
                }
            }
            let c = client.clone();
            let o = opts.clone();
            let url_owned = item.url.clone();
            let cancel_c = cancel.clone();
            futs.push(async move {
                if !wait_for.is_zero() {
                    tokio::time::sleep(wait_for).await;
                }
                if cancel_c.load(AtomicOrdering::Relaxed) {
                    return (
                        url_owned.clone(),
                        (
                            PageResult::Error {
                                url: url_owned,
                                depth: item.depth,
                                code: "cancelled".into(),
                                message: "crawl cancelled".into(),
                            },
                            Vec::new(),
                        ),
                    );
                }
                let res = fetch_one(&c, &url_owned, item.depth, &o).await;
                (url_owned, res)
            });
        }

        while let Some((_done_url, (page, follow))) = futs.next().await {
            match page {
                PageResult::Ok {
                    depth,
                    elapsed_ms,
                    doc,
                } => {
                    // Reject redirected final URLs that escaped crawl scope.
                    if depth > 0 && !in_scope(&doc.url) {
                        continue;
                    }
                    seen.insert(doc.url.clone());
                    let sh = u64::from_str_radix(&doc.simhash64, 16).ok();
                    let is_dup = opts.dedupe_simhash
                        && depth > 0
                        && sh.is_some_and(|v| {
                            hashes
                                .iter()
                                .any(|&p| rc_native::hamming64(p, v) <= opts.simhash_threshold)
                        });
                    if is_dup {
                        duplicates += 1;
                        let _ = tx
                            .send(PageResult::Duplicate {
                                url: doc.url,
                                depth,
                                simhash64: doc.simhash64,
                            })
                            .await;
                    } else {
                        if let Some(v) = sh {
                            hashes.push(v);
                        }
                        fetched += 1;
                        if depth < max_depth {
                            for next in follow {
                                if seen.len() >= 10_000 {
                                    break;
                                }
                                if in_scope(&next) && seen.insert(next.clone()) {
                                    frontier.push(Entry {
                                        priority: 1_000u32.saturating_sub((depth as u32 + 1) * 50),
                                        depth: depth + 1,
                                        url: next,
                                    });
                                }
                            }
                        }
                        let _ = tx
                            .send(PageResult::Ok {
                                depth,
                                elapsed_ms,
                                doc,
                            })
                            .await;
                    }
                }
                err @ PageResult::Error { .. } => {
                    errors += 1;
                    let _ = tx.send(err).await;
                }
                dup @ PageResult::Duplicate { .. } => {
                    duplicates += 1;
                    let _ = tx.send(dup).await;
                }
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

async fn fetch_one(
    client: &FetchClient,
    url: &str,
    depth: usize,
    opts: &CrawlOpts,
) -> (PageResult, Vec<String>) {
    let resp = match client
        .get(url, &FetchHeaders::default(), opts.respect_robots, None)
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return (
                PageResult::Error {
                    url: url.to_string(),
                    depth,
                    code: format!("{:?}", e.code()).to_ascii_lowercase(),
                    message: e.to_string(),
                },
                Vec::new(),
            );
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
            // Keep link extraction active even in Text mode while depth remains.
            let parse_mode = if opts.mode == ExtractMode::Text && depth < opts.depth {
                ExtractMode::Markdown
            } else {
                opts.mode
            };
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
                    let follow = doc.follow_links.clone();
                    (
                        PageResult::Ok {
                            depth,
                            elapsed_ms,
                            doc: Box::new(doc),
                        },
                        follow,
                    )
                }
                Ok(Err(e)) => (
                    PageResult::Error {
                        url: resp.url,
                        depth,
                        code: "parse_limit".into(),
                        message: e.to_string(),
                    },
                    Vec::new(),
                ),
                Err(_) => (
                    PageResult::Error {
                        url: resp.url,
                        depth,
                        code: "parse_limit".into(),
                        message: "parser task panicked".into(),
                    },
                    Vec::new(),
                ),
            }
        }
        Payload::Text { body, content_type } => {
            let final_url = resp.url.clone();
            let max_bytes = opts.max_bytes;
            let parsed = tokio::task::spawn_blocking(move || {
                render_text_document(&final_url, &content_type, &body, max_bytes)
            })
            .await;
            let Ok(mut doc) = parsed else {
                return (
                    PageResult::Error {
                        url: resp.url,
                        depth,
                        code: "parse_limit".into(),
                        message: "text renderer task panicked".into(),
                    },
                    Vec::new(),
                );
            };
            doc.meta.status = Some(resp.status);
            doc.meta.etag = resp.etag;
            doc.meta.last_modified = resp.last_modified;
            (
                PageResult::Ok {
                    depth,
                    elapsed_ms,
                    doc: Box::new(doc),
                },
                Vec::new(),
            )
        }
        _ => (
            PageResult::Error {
                url: resp.url,
                depth,
                code: "body_limit".into(),
                message: "unsupported binary response".into(),
            },
            Vec::new(),
        ),
    }
}
