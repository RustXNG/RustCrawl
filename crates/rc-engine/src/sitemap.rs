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
use crate::url_norm::{normalize, normalize_url, resolve_href, same_or_subdomain, same_origin};

pub const MAX_DISCOVER_URLS: usize = 5_000;
const MAX_SITEMAP_ENTRIES: usize = 50_000;
const MAX_SITEMAPS: usize = 32;
const MAX_GZ_BYTES: u64 = 16 * 1024 * 1024;
/// Reported errors are capped so a hostile sitemap cannot inflate the report.
const MAX_ERRORS: usize = 64;
const DEADLINE: Duration = Duration::from_secs(45);

fn push_error(errors: &mut Vec<String>, message: String) {
    if errors.len() < MAX_ERRORS {
        errors.push(message);
    }
}

/// Inflates a gzip sitemap, refusing output larger than [`MAX_GZ_BYTES`].
fn gunzip_capped(bytes: &[u8]) -> std::result::Result<Vec<u8>, ()> {
    let mut buf = Vec::new();
    let mut decoder = GzDecoder::new(bytes).take(MAX_GZ_BYTES + 1);
    decoder.read_to_end(&mut buf).map_err(|_| ())?;
    if buf.len() as u64 > MAX_GZ_BYTES {
        return Err(());
    }
    Ok(buf)
}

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
    pub skip_seed_links: bool,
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

    let url_in_scope = |u: &Url| -> bool {
        if opts.include_subdomains {
            same_or_subdomain(&seed_url, u)
        } else {
            same_origin(&seed_url, u)
        }
    };
    let in_scope = |cand: &str| Url::parse(cand).is_ok_and(|u| url_in_scope(&u));
    let matches_kw = |cand: &str| match &kw {
        None => true,
        Some(k) => contains_ignore_ascii_case(cand, k),
    };

    let mut seen = BTreeSet::new();
    let mut urls = Vec::new();
    let mut errors = Vec::new();
    let mut used_sitemap = false;
    let mut truncated = false;

    if !opts.skip_sitemaps {
        let robots = client.robots_for(&seed_url).await;
        // Sitemaps named by robots.txt are trusted across hosts (e.g. CDNs).
        let mut queue: Vec<(String, DiscoverySource)> = robots
            .sitemaps()
            .iter()
            .take(MAX_SITEMAPS)
            .map(|s| (s.clone(), DiscoverySource::Sitemap))
            .collect();
        if queue.is_empty() {
            queue.push((format!("{origin}/sitemap.xml"), DiscoverySource::Sitemap));
        }

        let mut visited = BTreeSet::new();
        while let Some((sm_url, source)) = queue.pop() {
            let Some(key) = normalize(&sm_url) else {
                continue;
            };
            if visited.contains(&key) {
                continue;
            }
            if visited.len() >= MAX_SITEMAPS || urls.len() >= limit || Instant::now() >= deadline {
                if !queue.is_empty() || urls.len() >= limit {
                    truncated = true;
                }
                break;
            }
            visited.insert(key);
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
                    push_error(&mut errors, format!("{sm_url}: {e}"));
                    continue;
                }
            };
            let xml = match resp.payload {
                Payload::Text { body, .. } | Payload::Html { body, .. } => body.into_bytes(),
                Payload::Binary { bytes, .. }
                    if sm_url.ends_with(".gz") || bytes.starts_with(&[0x1f, 0x8b]) =>
                {
                    // Inflation is CPU-bound and unbounded in time, so keep it off
                    // the async worker threads.
                    let inflated = tokio::task::spawn_blocking(move || gunzip_capped(&bytes)).await;
                    match inflated {
                        Ok(Ok(buf)) => buf,
                        _ => {
                            push_error(
                                &mut errors,
                                format!("{sm_url}: gzip sitemap invalid or exceeds cap"),
                            );
                            continue;
                        }
                    }
                }
                _ => continue,
            };
            match parse_sitemap_xml(&xml, MAX_SITEMAP_ENTRIES) {
                Ok(parsed_sm) => {
                    let SitemapParsed {
                        is_index,
                        entries,
                        truncated: hit_cap,
                        error,
                    } = parsed_sm;
                    if let Some(e) = error {
                        push_error(&mut errors, format!("{sm_url}: {e}"));
                    }
                    used_sitemap = true;
                    if hit_cap {
                        truncated = true;
                    }
                    if is_index {
                        let index_url = Url::parse(&sm_url).ok();
                        for (loc, _) in entries {
                            if queue.len() >= MAX_SITEMAPS {
                                truncated = true;
                                break;
                            }
                            // An index may also reference files on its own host.
                            let allowed = Url::parse(&loc).is_ok_and(|child| {
                                index_url
                                    .as_ref()
                                    .is_some_and(|index| same_origin(index, &child))
                                    || url_in_scope(&child)
                            });
                            if allowed {
                                queue.push((loc, DiscoverySource::SitemapIndex));
                            } else {
                                push_error(
                                    &mut errors,
                                    format!("{loc}: skipped out-of-scope sitemap"),
                                );
                            }
                        }
                    } else {
                        for (loc, lastmod) in entries {
                            if urls.len() >= limit {
                                truncated = true;
                                break;
                            }
                            let Some(parsed) = normalize_url(&loc) else {
                                continue;
                            };
                            if !url_in_scope(&parsed) {
                                continue;
                            }
                            let norm = String::from(parsed);
                            if matches_kw(&norm) && seen.insert(norm.clone()) {
                                urls.push(DiscoveredUrl {
                                    url: norm,
                                    source,
                                    lastmod,
                                });
                            }
                        }
                    }
                }
                Err(e) => push_error(&mut errors, format!("{sm_url}: {e}")),
            }
        }
    }

    if urls.is_empty() && !opts.skip_seed_links && Instant::now() < deadline {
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
            if let Ok(parsed) = rc_native::parse_html_to_doc(&body, false, 64 * 1024)
                && !parsed.nofollow
            {
                let base = if !parsed.base_href.is_empty() {
                    final_base.join(&parsed.base_href).unwrap_or(final_base)
                } else {
                    final_base
                };
                for (nofollow, href) in parsed.links {
                    if nofollow {
                        continue;
                    }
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

// `needle` must be non-empty.
fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
}

pub struct SitemapParsed {
    pub is_index: bool,
    pub entries: Vec<(String, Option<String>)>,
    pub truncated: bool,
    /// First problem skipped over while salvaging entries.
    pub error: Option<String>,
}

/// Parses a sitemap, keeping entries read before any malformed XML.
pub fn parse_sitemap_xml(xml: &[u8], limit: usize) -> Result<SitemapParsed> {
    let mut reader = Reader::from_reader(xml);
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Element {
        Root,
        Entry,
        Loc,
        Lastmod,
        Other,
    }
    let mut stack = Vec::new();
    let mut text = String::new();
    let mut is_index = false;
    let mut loc = None;
    let mut lastmod = None;
    let mut out = Vec::new();
    let mut hit_cap = false;
    let mut entry_prefix = None;
    let mut error = None;
    let mut bad_text = false;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let prefix = e.name().prefix().map(|p| p.into_inner());
                let element = match (stack.last(), e.local_name().as_ref()) {
                    (None, "sitemapindex") => {
                        is_index = true;
                        Element::Root
                    }
                    (None, "urlset") => Element::Root,
                    (Some(Element::Root) | None, "url" | "sitemap") => {
                        entry_prefix = prefix.map(str::to_owned);
                        Element::Entry
                    }
                    (Some(Element::Entry), "loc") if prefix == entry_prefix.as_deref() => {
                        Element::Loc
                    }
                    (Some(Element::Entry), "lastmod") if prefix == entry_prefix.as_deref() => {
                        Element::Lastmod
                    }
                    _ => Element::Other,
                };
                if matches!(element, Element::Loc | Element::Lastmod) {
                    text.clear();
                    bad_text = false;
                }
                stack.push(element);
            }
            Ok(Event::End(_)) => match stack.pop() {
                Some(Element::Loc | Element::Lastmod) if bad_text => {}
                Some(Element::Loc) if !text.trim().is_empty() => loc = Some(text.trim().to_owned()),
                Some(Element::Lastmod) if !text.trim().is_empty() => {
                    lastmod = Some(text.trim().to_owned())
                }
                Some(Element::Entry) => {
                    if let Some(url) = loc.take() {
                        if out.len() >= limit {
                            hit_cap = true;
                            break;
                        }
                        out.push((url, lastmod.take()));
                    }
                    lastmod = None;
                }
                _ => {}
            },
            Ok(event @ (Event::Text(_) | Event::GeneralRef(_) | Event::CData(_)))
                if matches!(stack.last(), Some(Element::Loc | Element::Lastmod)) =>
            {
                match event {
                    Event::Text(e) => text.push_str(&e.xml10_content()),
                    Event::CData(e) => text.push_str(&e.xml10_content()),
                    Event::GeneralRef(e) => {
                        let decoded = match &*e {
                            "amp" => Some('&'),
                            "lt" => Some('<'),
                            "gt" => Some('>'),
                            "quot" => Some('"'),
                            "apos" => Some('\''),
                            _ => e.resolve_char_ref().ok().flatten(),
                        };
                        match decoded {
                            Some(c) => text.push(c),
                            None => {
                                bad_text = true;
                                error.get_or_insert_with(|| "invalid sitemap reference".to_owned());
                            }
                        }
                    }
                    _ => unreachable!(),
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                let message = format!("invalid sitemap XML: {e}");
                if out.is_empty() {
                    return Err(Error::ParseLimit(message));
                }
                tracing::warn!(entries = out.len(), "{message}; keeping parsed entries");
                error = Some(message);
                break;
            }
            _ => {}
        }
    }
    Ok(SitemapParsed {
        is_index,
        entries: out,
        truncated: hit_cap,
        error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gzip_cap_and_error_cap_bound_the_report() {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write;

        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder
            .write_all(&vec![b'a'; (MAX_GZ_BYTES + 1) as usize])
            .expect("compress");
        let inflated = encoder.finish().expect("finish");
        assert!(
            gunzip_capped(&inflated).is_err(),
            "an inflating sitemap must stop at the cap"
        );

        let mut errors = Vec::new();
        for index in 0..MAX_ERRORS + 5 {
            push_error(&mut errors, format!("e{index}"));
        }
        assert_eq!(errors.len(), MAX_ERRORS);
        assert_eq!(errors[0], "e0");
        assert_eq!(errors[MAX_ERRORS - 1], format!("e{}", MAX_ERRORS - 1));
    }

    #[test]
    fn keeps_page_loc_and_joins_xml_fragments() {
        let xml=br#"<urlset><url><loc> https://example.com/?a=1&amp;b=2 </loc><image:image><image:loc>image</image:loc></image:image><image:loc>other</image:loc></url>
<url><loc>x<![CDATA[y&]]>&lt;&gt;&apos;&quot;&#97;&#x62;</loc><lastmod> 2026 </lastmod></url></urlset>"#;
        assert_eq!(
            parse_sitemap_xml(xml, 2).unwrap().entries,
            vec![
                ("https://example.com/?a=1&b=2".into(), None),
                ("xy&<>'\"ab".into(), Some("2026".into()))
            ]
        );
    }

    #[tokio::test]
    async fn visits_self_referencing_index_once_and_detects_gzip_without_suffix() {
        use axum::{Router, routing::get};
        use std::io::Write;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let index = format!(
            "<sitemapindex><sitemap><loc>{base}/nested</loc></sitemap><sitemap><loc>{base}/sitemap.xml</loc></sitemap></sitemapindex>"
        );
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        write!(gz, "<urlset><url><loc>{base}/page</loc></url></urlset>").unwrap();
        let data = gz.finish().unwrap();
        let app = Router::new()
            .route(
                "/sitemap.xml",
                get(move || async move {
                    counter.fetch_add(1, Ordering::Relaxed);
                    index
                }),
            )
            .route(
                "/nested",
                get(move || async move { ([("content-type", "application/xml")], data) }),
            );
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let client = FetchClient::new(crate::net::FetchConfig {
            allow_private_for_tests: true,
            ..Default::default()
        })
        .unwrap();
        let report = discover_site(
            &client,
            &base,
            &DiscoverOpts {
                limit: 10,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(hits.load(Ordering::Relaxed), 1);
        assert_eq!(report.urls.len(), 1);
        assert_eq!(report.urls[0].url, format!("{base}/page"));
        assert!(!report.truncated);
    }

    #[test]
    fn malformed_xml_keeps_earlier_entries() {
        let xml = b"<urlset><url><loc>https://a/1</loc></url><url><loc>https://a/&bad;</loc></url>\
<url><loc>https://a/2</loc></url><url><loc>https://a/3</wrong></url></urlset>";
        let parsed = parse_sitemap_xml(xml, 10).unwrap();
        let locs: Vec<_> = parsed.entries.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(locs, ["https://a/1", "https://a/2"]);
        assert!(parsed.error.is_some());
        assert!(parse_sitemap_xml(b"<urlset></wrong>", 10).is_err());
    }

    #[tokio::test]
    async fn robots_listed_cross_host_sitemaps_yield_only_in_scope_pages() {
        use axum::{Router, routing::get};
        let site = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cdn = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", site.local_addr().unwrap());
        let cdn_base = format!("http://{}", cdn.local_addr().unwrap());
        let robots = format!("Sitemap: {cdn_base}/index.xml\n");
        let index = format!(
            "<sitemapindex><sitemap><loc>{cdn_base}/pages.xml</loc></sitemap></sitemapindex>"
        );
        let pages = format!(
            "<urlset><url><loc>{base}/page</loc></url><url><loc>{cdn_base}/asset</loc></url></urlset>"
        );
        let site_app = Router::new().route("/robots.txt", get(move || async move { robots }));
        let cdn_app = Router::new()
            .route("/index.xml", get(move || async move { index }))
            .route("/pages.xml", get(move || async move { pages }));
        tokio::spawn(async move { axum::serve(site, site_app).await.unwrap() });
        tokio::spawn(async move { axum::serve(cdn, cdn_app).await.unwrap() });
        let client = FetchClient::new(crate::net::FetchConfig {
            allow_private_for_tests: true,
            ..Default::default()
        })
        .unwrap();
        let opts = DiscoverOpts {
            limit: 10,
            ..Default::default()
        };
        let report = discover_site(&client, &base, &opts).await.unwrap();
        let urls: Vec<_> = report.urls.iter().map(|u| u.url.as_str()).collect();
        assert_eq!(urls, [format!("{base}/page")]);
        assert!(report.used_sitemap);
    }
}
