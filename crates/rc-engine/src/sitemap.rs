//! Site URL discovery via robots.txt sitemaps, XML/gzip indexes, and zero-DOM seed links.

use std::collections::BTreeSet;
use std::io::Read;
use std::time::{Duration, Instant};

use flate2::read::GzDecoder;
use quick_xml::Reader;
use quick_xml::events::Event;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::error::{Error, Result};
use crate::net::{FetchClient, FetchHeaders, Payload};
use crate::url_norm::{normalize, resolve_href, same_or_subdomain, same_origin};

pub const MAX_DISCOVER_URLS: usize = 5_000;
const MAX_SITEMAP_ENTRIES: usize = 50_000;
const MAX_SITEMAPS: usize = 32;
const MAX_GZ_BYTES: u64 = 16 * 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(45);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscoverySource {
    Sitemap,
    SitemapIndex,
    SeedLink,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredUrl {
    pub url: String,
    pub source: DiscoverySource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lastmod: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct DiscoverOpts {
    pub limit: usize,
    pub filter: Option<String>,
    pub include_subdomains: bool,
    pub skip_sitemaps: bool,
    pub respect_robots: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoverReport {
    pub seed: String,
    pub origin: String,
    pub urls: Vec<DiscoveredUrl>,
    pub used_sitemap: bool,
    pub truncated: bool,
    pub elapsed_ms: u64,
    pub errors: Vec<String>,
}

pub async fn discover_site(
    client: &FetchClient,
    seed: &str,
    opts: &DiscoverOpts,
) -> Result<DiscoverReport> {
    let started = Instant::now();
    let deadline = started + DEADLINE;
    let limit = opts.limit.clamp(1, MAX_DISCOVER_URLS);
    let norm_seed =
        normalize(seed).ok_or_else(|| Error::InvalidInput("invalid HTTP(S) seed URL".into()))?;
    let seed_url = Url::parse(&norm_seed).map_err(|_| Error::InvalidInput("invalid URL".into()))?;
    let origin = seed_url.origin().ascii_serialization();
    let kw = opts
        .filter
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    let in_scope = |cand: &str| -> bool {
        let Ok(u) = Url::parse(cand) else {
            return false;
        };
        if opts.include_subdomains {
            same_or_subdomain(&seed_url, &u)
        } else {
            same_origin(&seed_url, &u)
        }
    };
    let matches_kw = |cand: &str| match &kw {
        None => true,
        Some(k) => cand.to_ascii_lowercase().contains(k),
    };

    let mut seen = BTreeSet::new();
    let mut urls = Vec::new();
    let mut errors = Vec::new();
    let mut used_sitemap = false;
    let mut truncated = false;

    if !opts.skip_sitemaps {
        let robots = client.robots_for(&seed_url).await;
        let mut queue: Vec<(String, DiscoverySource)> = robots
            .sitemaps()
            .iter()
            .take(MAX_SITEMAPS)
            .map(|s| (s.clone(), DiscoverySource::Sitemap))
            .collect();
        if queue.is_empty() {
            queue.push((format!("{origin}/sitemap.xml"), DiscoverySource::Sitemap));
        }

        let mut followed = 0usize;
        while let Some((sm_url, source)) = queue.pop() {
            if followed >= MAX_SITEMAPS || urls.len() >= limit || Instant::now() >= deadline {
                if !queue.is_empty() || urls.len() >= limit {
                    truncated = true;
                }
                break;
            }
            followed += 1;
            if !in_scope(&sm_url) {
                errors.push(format!("{sm_url}: skipped out-of-scope sitemap"));
                continue;
            }
            let resp = match client
                .get(
                    &sm_url,
                    &FetchHeaders::default(),
                    opts.respect_robots,
                    Some(Duration::from_secs(8)),
                )
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    errors.push(format!("{sm_url}: {e}"));
                    continue;
                }
            };
            let xml = match resp.payload {
                Payload::Text { body, .. } | Payload::Html { body, .. } => body.into_bytes(),
                Payload::Binary { bytes, .. } if sm_url.ends_with(".gz") => {
                    let dec = GzDecoder::new(bytes.as_slice());
                    let mut buf = Vec::new();
                    if dec.take(MAX_GZ_BYTES + 1).read_to_end(&mut buf).is_err()
                        || buf.len() as u64 > MAX_GZ_BYTES
                    {
                        errors.push(format!("{sm_url}: gzip sitemap invalid or exceeds cap"));
                        continue;
                    }
                    buf
                }
                _ => continue,
            };
            match parse_sitemap_xml(&xml, MAX_SITEMAP_ENTRIES) {
                Ok(parsed_sm) => {
                    let SitemapParsed {
                        is_index,
                        entries,
                        truncated: hit_cap,
                    } = parsed_sm;
                    used_sitemap = true;
                    if hit_cap {
                        truncated = true;
                    }
                    if is_index {
                        for (loc, _) in entries {
                            if queue.len() >= MAX_SITEMAPS {
                                truncated = true;
                                break;
                            }
                            if in_scope(&loc) {
                                queue.push((loc, DiscoverySource::SitemapIndex));
                            }
                        }
                    } else {
                        for (loc, lastmod) in entries {
                            if urls.len() >= limit {
                                truncated = true;
                                break;
                            }
                            let Some(norm) = normalize(&loc) else {
                                continue;
                            };
                            if in_scope(&norm) && matches_kw(&norm) && seen.insert(norm.clone()) {
                                urls.push(DiscoveredUrl {
                                    url: norm,
                                    source,
                                    lastmod,
                                });
                            }
                        }
                    }
                }
                Err(e) => errors.push(format!("{sm_url}: {e}")),
            }
        }
    }

    if urls.is_empty() && Instant::now() < deadline {
        let resp = client
            .get(
                &norm_seed,
                &FetchHeaders::default(),
                opts.respect_robots,
                None,
            )
            .await?;
        if let Payload::Html { body, .. } = resp.payload {
            let final_base = Url::parse(&resp.url).unwrap_or(seed_url.clone());
            if let Ok(parsed) = rc_native::parse_html_to_doc(&body, false, 64 * 1024) {
                let base = if !parsed.base_href.is_empty() {
                    final_base.join(&parsed.base_href).unwrap_or(final_base)
                } else {
                    final_base
                };
                for (_, href) in parsed.links {
                    if urls.len() >= limit {
                        truncated = true;
                        break;
                    }
                    let Some(resolved) = resolve_href(&base, &href) else {
                        continue;
                    };
                    if in_scope(&resolved) && matches_kw(&resolved) && seen.insert(resolved.clone())
                    {
                        urls.push(DiscoveredUrl {
                            url: resolved,
                            source: DiscoverySource::SeedLink,
                            lastmod: None,
                        });
                    }
                }
            }
        }
    }

    Ok(DiscoverReport {
        seed: norm_seed,
        origin,
        urls,
        used_sitemap,
        truncated,
        elapsed_ms: started.elapsed().as_millis() as u64,
        errors,
    })
}

pub struct SitemapParsed {
    pub is_index: bool,
    pub entries: Vec<(String, Option<String>)>,
    pub truncated: bool,
}

pub fn parse_sitemap_xml(xml: &[u8], limit: usize) -> Result<SitemapParsed> {
    let mut reader = Reader::from_reader(xml);
    reader.config_mut().trim_text(true);
    let mut is_index = false;
    let mut in_loc = false;
    let mut in_lastmod = false;
    let mut loc = None;
    let mut lastmod = None;
    let mut out = Vec::new();
    let mut hit_cap = false;
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                "sitemapindex" => is_index = true,
                "loc" => in_loc = true,
                "lastmod" => in_lastmod = true,
                _ => {}
            },
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                "loc" => in_loc = false,
                "lastmod" => in_lastmod = false,
                "url" | "sitemap" => {
                    if let Some(u) = loc.take() {
                        if out.len() < limit {
                            out.push((u, lastmod.take()));
                        } else {
                            hit_cap = true;
                            break;
                        }
                    } else {
                        lastmod = None;
                    }
                }
                _ => {}
            },
            Ok(Event::Text(e)) => {
                let s = e.xml10_content().into_owned();
                if in_loc && !s.is_empty() {
                    loc = Some(s);
                } else if in_lastmod && !s.is_empty() {
                    lastmod = Some(s);
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(Error::ParseLimit(format!("invalid sitemap XML: {e}"))),
            _ => {}
        }
        buf.clear();
    }
    Ok(SitemapParsed {
        is_index,
        entries: out,
        truncated: hit_cap,
    })
}
