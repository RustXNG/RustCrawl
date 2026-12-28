//! Document model backed by `rc-native`'s zero-DOM C11+ASM engine plus non-HTML renderers.

use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use url::Url;

use crate::error::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtractMode {
    /// Zero-DOM single-pass Markdown, metadata, links, and JSON-LD.
    #[default]
    Markdown,
    /// Plain text with metadata and crawl links.
    Text,
    /// Markdown plus raw HTML retained on the response.
    Full,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Meta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canonical: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lang: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modified: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub site_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub og_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub og_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub robots: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub feeds: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty", default)]
    pub alternates: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prev: Option<String>,
    #[serde(default)]
    pub noindex: bool,
    #[serde(default)]
    pub nofollow: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChunkKind {
    Prose,
    Code,
    Table,
    List,
    Mixed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Chunk {
    pub id: String,
    pub index: usize,
    pub headings: Vec<String>,
    pub kind: ChunkKind,
    pub text: String,
    pub tokens_est: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Document {
    pub url: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
    pub meta: Meta,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub links: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub follow_links: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub json_ld: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub chunks: Vec<Chunk>,
    pub xxh64: String,
    pub simhash64: String,
    pub sha256: String,
    pub spa_hint: bool,
    pub truncated: bool,
    pub parse_us: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meta_refresh: Option<String>,
}

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

fn u64_hex(v: u64) -> String {
    let mut buf = [0u8; 16];
    let mut x = v;
    for slot in buf.iter_mut().rev() {
        *slot = HEX_LOWER[(x & 0xf) as usize];
        x >>= 4;
    }
    String::from_utf8(buf.to_vec()).unwrap_or_default()
}

fn chunk_id(hash: u64) -> String {
    let mut buf = [0u8; 18];
    buf[0] = b'c';
    buf[1] = b'_';
    let mut x = hash;
    for slot in buf[2..].iter_mut().rev() {
        *slot = HEX_LOWER[(x & 0xf) as usize];
        x >>= 4;
    }
    String::from_utf8(buf.to_vec()).unwrap_or_default()
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut buf = Vec::with_capacity(bytes.len() * 2);
    for &b in bytes {
        buf.push(HEX_LOWER[(b >> 4) as usize]);
        buf.push(HEX_LOWER[(b & 0xf) as usize]);
    }
    String::from_utf8(buf).unwrap_or_default()
}

fn opt(s: String) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_string())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    bytes_to_hex(&Sha256::digest(bytes))
}

fn starts_with_ignore_ascii_case(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

fn is_tracking_param_fast(name: &str) -> bool {
    if name.len() >= 4 && name.as_bytes()[..4].eq_ignore_ascii_case(b"utm_") {
        return true;
    }
    name.eq_ignore_ascii_case("fbclid")
        || name.eq_ignore_ascii_case("gclid")
        || name.eq_ignore_ascii_case("msclkid")
        || name.eq_ignore_ascii_case("mc_cid")
        || name.eq_ignore_ascii_case("mc_eid")
        || name.eq_ignore_ascii_case("yclid")
        || name.eq_ignore_ascii_case("ref_src")
        || name.eq_ignore_ascii_case("igshid")
        || name.eq_ignore_ascii_case("_ga")
        || name.eq_ignore_ascii_case("mkt_tok")
        || name.eq_ignore_ascii_case("_hsenc")
}

/// Bytes that `Url` keeps verbatim in both the path and the query.
const URL_VERBATIM: [bool; 256] = {
    let mut table = [false; 256];
    let mut b = 0;
    while b < 128 {
        table[b] = (b as u8).is_ascii_alphanumeric();
        b += 1;
    }
    let extra = b"-_~/.:()+,!=@;$&*";
    let mut i = 0;
    while i < extra.len() {
        table[extra[i] as usize] = true;
        i += 1;
    }
    table
};

/// Strips the fragment when `t` is a path and query that `Url` would leave unchanged.
fn normalized_path_query(t: &str) -> Option<&str> {
    let bytes = t.as_bytes();
    let mut query = None;
    let mut end = bytes.len();
    let mut prev = b'/';
    for (i, &b) in bytes.iter().enumerate() {
        if URL_VERBATIM[b as usize] {
            // Dot segments need real path resolution.
            if b == b'.' && prev == b'/' && query.is_none() {
                return None;
            }
        } else if b == b'#' {
            end = i;
            break;
        } else if b == b'?' {
            query.get_or_insert(i + 1);
        } else if b != b'%'
            || query.is_some()
            || bytes
                .get(i + 1..i + 3)
                .is_none_or(|hex| hex.eq_ignore_ascii_case(b"2e"))
        {
            return None;
        }
        prev = b;
    }
    let tracked = query.is_some_and(|q| {
        t[q..end]
            .split('&')
            .any(|pair| is_tracking_param_fast(pair.split('=').next().unwrap_or(pair)))
    });
    (!tracked).then(|| &t[..end])
}

/// Length of a lowercase DNS host that `Url` would leave unchanged, ending at a `/`.
fn normalized_host_len(rest: &str) -> Option<usize> {
    let len = rest.find('/')?;
    let host = &rest[..len];
    let plain = host.split('.').all(|label| {
        (1..=63).contains(&label.len())
            && !label.starts_with('-')
            && !label.ends_with('-')
            && !label.contains("--")
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    });
    // A last label that starts with a letter rules out IPv4 forms.
    let named = host
        .rsplit('.')
        .next()
        .is_some_and(|l| l.as_bytes().first().is_some_and(u8::is_ascii_lowercase));
    (plain && named && len <= 253).then_some(len)
}

/// Resolves links whose normal form is a plain concatenation; `None` defers to `Url`.
fn resolve_verbatim(base: &Url, t: &str) -> Option<String> {
    for scheme in ["https://", "http://"] {
        if let Some(rest) = t.strip_prefix(scheme) {
            let host = normalized_host_len(rest)?;
            let tail = normalized_path_query(&rest[host..])?;
            return Some(t[..scheme.len() + host + tail.len()].to_string());
        }
    }
    if !matches!(base.scheme(), "http" | "https")
        || !base.has_host()
        || !base.username().is_empty()
        || base.password().is_some()
    {
        return None;
    }
    let origin = &base[..url::Position::BeforePath];
    let (dir, rest) = if t.starts_with('/') {
        if t.starts_with("//") {
            return None;
        }
        ("", t)
    } else {
        let path = base.path();
        let mut dir = &path[..=path.rfind('/')?];
        let mut rest = t;
        while let Some(up) = rest.strip_prefix("../") {
            rest = up;
            let parent = &dir[..dir.len() - 1];
            dir = parent.rfind('/').map_or("/", |i| &dir[..=i]);
        }
        // A first segment with a colon could be a scheme.
        let first = rest.split(['/', '?', '#']).next().unwrap_or(rest);
        if !first.starts_with(|c: char| c.is_ascii_alphanumeric()) || first.contains(':') {
            return None;
        }
        (dir, rest)
    };
    let tail = normalized_path_query(rest)?;
    let mut out = String::with_capacity(origin.len() + dir.len() + tail.len());
    out.push_str(origin);
    out.push_str(dir);
    out.push_str(tail);
    Some(out)
}

fn resolve_href_fast(base: &Url, raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty()
        || t.starts_with('#')
        || starts_with_ignore_ascii_case(t, "javascript:")
        || starts_with_ignore_ascii_case(t, "mailto:")
        || starts_with_ignore_ascii_case(t, "tel:")
        || starts_with_ignore_ascii_case(t, "data:")
    {
        return None;
    }
    resolve_verbatim(base, t).or_else(|| resolve_with_url(base, t))
}

fn resolve_with_url(base: &Url, t: &str) -> Option<String> {
    let mut url = base.join(t).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    url.host_str()?;
    url.set_fragment(None);
    let _ = url.set_username("");
    let _ = url.set_password(None);
    if let Some(q) = url.query() {
        let might_track = q.contains('%')
            || q.split('&').any(|pair| {
                let key = pair.split_once('=').map_or(pair, |(k, _)| k);
                is_tracking_param_fast(key)
            });
        if might_track && url.query_pairs().any(|(k, _)| is_tracking_param_fast(&k)) {
            let kept: Vec<(String, String)> = url
                .query_pairs()
                .filter(|(k, _)| !is_tracking_param_fast(k))
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            if kept.is_empty() {
                url.set_query(None);
            } else {
                let mut pairs = url.query_pairs_mut();
                pairs.clear();
                pairs.extend_pairs(kept.iter().map(|(k, v)| (k.as_str(), v.as_str())));
            }
        }
    }
    Some(String::from(url))
}

#[derive(Debug, Clone, Copy)]
pub struct ParseOpts<'a> {
    pub mode: ExtractMode,
    pub only_main: bool,
    pub max_bytes: usize,
    pub include_chunks: bool,
    pub x_robots_tag: Option<&'a str>,
    pub link_header: Option<&'a str>,
}

impl Default for ParseOpts<'_> {
    fn default() -> Self {
        Self {
            mode: ExtractMode::Markdown,
            only_main: true,
            max_bytes: 1024 * 1024,
            include_chunks: false,
            x_robots_tag: None,
            link_header: None,
        }
    }
}

fn robots_directives(header: &str) -> (bool, bool) {
    let (mut noindex, mut nofollow) = (false, false);
    for hdr in header.lines() {
        let mut applies = true;
        for part in hdr.split(',') {
            let mut directive = part.trim();
            if let Some((agent, rest)) = directive.split_once(':') {
                let agent = agent.trim();
                if ![
                    "unavailable_after",
                    "max-snippet",
                    "max-image-preview",
                    "max-video-preview",
                ]
                .iter()
                .any(|k| agent.eq_ignore_ascii_case(k))
                {
                    applies = agent == "*" || agent.eq_ignore_ascii_case("rustcrawl");
                    directive = rest.trim();
                } else {
                    continue;
                }
            }
            if applies {
                for token in directive.split_ascii_whitespace() {
                    let none = token.eq_ignore_ascii_case("none");
                    noindex |= none || token.eq_ignore_ascii_case("noindex");
                    nofollow |= none || token.eq_ignore_ascii_case("nofollow");
                }
            }
        }
    }
    (noindex, nofollow)
}

/// Extracts content and resolves document links independently of output mode.
pub fn parse_html_document(url: &str, html: &str, opts: ParseOpts<'_>) -> Result<Document> {
    let ParseOpts {
        mode,
        only_main,
        max_bytes,
        include_chunks,
        x_robots_tag,
        link_header,
    } = opts;
    let t0 = std::time::Instant::now();
    let cap = max_bytes.clamp(256, 8 * 1024 * 1024);
    let digest = sha256_hex(html.as_bytes());

    let (header_noindex, header_nofollow) = x_robots_tag.map(robots_directives).unwrap_or_default();
    let parsed = if only_main {
        rc_native::distill_html(
            html,
            &rc_native::DistillOpts {
                // Keep relative links in `doc.content` unexpanded for SimHash parity with `parse_html_to_doc`.
                url: String::new(),
                plain_text: mode == ExtractMode::Text,
                keep_title: true,
                keep_all: false,
                skip_links: false,
                max_bytes: cap,
            },
        )
        .map(|d| d.parsed)
    } else if mode == ExtractMode::Text {
        rc_native::parse_html_to_text(html, only_main, cap)
    } else {
        rc_native::parse_html_to_doc(html, only_main, cap)
    }
    .map_err(|msg| Error::ParseLimit(msg.to_string()))?;
    let spa_hint = parsed.looks_like_spa();

    let served = Url::parse(url).ok();
    let base = if !parsed.base_href.is_empty() {
        served
            .as_ref()
            .and_then(|u| u.join(parsed.base_href.trim()).ok())
            .or_else(|| served.clone())
    } else {
        served.clone()
    };

    let noindex = parsed.noindex || header_noindex;
    let nofollow = parsed.nofollow || header_nofollow;

    #[derive(Clone, Copy)]
    enum LinkSlot {
        InLinks(usize),
        InFollow(usize),
    }
    struct ResolvedEntry {
        slot: LinkSlot,
        followed: bool,
    }

    let cap_hint = parsed.links.len().min(512);
    // Value tracks whether this raw href has already been seen as followable.
    let mut seen_raw: HashMap<&str, bool> = HashMap::with_capacity(cap_hint);
    let mut seen_resolved: HashMap<u64, ResolvedEntry> = HashMap::with_capacity(cap_hint);
    let mut collisions: Vec<(String, bool)> = Vec::new();
    let mut links = Vec::with_capacity(cap_hint);
    let mut follow_links = Vec::with_capacity(if nofollow { 0 } else { cap_hint });
    for (nf, raw_href) in &parsed.links {
        let effective_nf = *nf || nofollow;
        if links.len() >= 2_000 {
            if nofollow || follow_links.len() >= 2_000 {
                break;
            }
            if effective_nf {
                continue;
            }
        }
        match seen_raw.entry(raw_href.as_str()) {
            Entry::Occupied(mut entry) => {
                if effective_nf || *entry.get() {
                    continue;
                }
                entry.insert(true);
            }
            Entry::Vacant(entry) => {
                entry.insert(!effective_nf);
            }
        }
        let Some(resolved) = base.as_ref().and_then(|b| resolve_href_fast(b, raw_href)) else {
            continue;
        };
        if resolved.is_empty() {
            continue;
        }
        let hash = rc_native::xxh64(resolved.as_bytes(), 0);
        match seen_resolved.entry(hash) {
            Entry::Vacant(entry) => {
                let slot = if links.len() < 2_000 && !effective_nf && follow_links.len() < 2_000 {
                    links.push(resolved.clone());
                    let idx = follow_links.len();
                    follow_links.push(resolved);
                    LinkSlot::InFollow(idx)
                } else if links.len() < 2_000 {
                    let idx = links.len();
                    links.push(resolved);
                    LinkSlot::InLinks(idx)
                } else {
                    let idx = follow_links.len();
                    follow_links.push(resolved);
                    LinkSlot::InFollow(idx)
                };
                entry.insert(ResolvedEntry {
                    slot,
                    followed: !effective_nf,
                });
            }
            Entry::Occupied(mut occupied) => {
                let entry = occupied.get_mut();
                let existing = match entry.slot {
                    LinkSlot::InLinks(idx) => links[idx].as_str(),
                    LinkSlot::InFollow(idx) => follow_links[idx].as_str(),
                };
                if existing == resolved {
                    if !effective_nf && !entry.followed {
                        entry.followed = true;
                        if follow_links.len() < 2_000 {
                            follow_links.push(resolved);
                        }
                    }
                } else if let Some((_, already_follow)) =
                    collisions.iter_mut().find(|(s, _)| s == &resolved)
                {
                    if !effective_nf && !*already_follow {
                        *already_follow = true;
                        if follow_links.len() < 2_000 {
                            follow_links.push(resolved);
                        }
                    }
                } else {
                    if links.len() < 2_000 && !effective_nf && follow_links.len() < 2_000 {
                        links.push(resolved.clone());
                        follow_links.push(resolved.clone());
                    } else if links.len() < 2_000 {
                        links.push(resolved.clone());
                    } else if !effective_nf && follow_links.len() < 2_000 {
                        follow_links.push(resolved.clone());
                    }
                    collisions.push((resolved, !effective_nf));
                }
            }
        }
    }

    let robots_raw = opt(parsed.robots).or_else(|| x_robots_tag.map(str::to_owned));

    let mut alternates = BTreeMap::new();
    for (lang, href) in parsed.alternates {
        if let Some(resolved) = base.as_ref().and_then(|b| resolve_href_fast(b, &href)) {
            alternates.entry(lang).or_insert(resolved);
        }
    }
    let feeds = parsed
        .feeds
        .into_iter()
        .filter_map(|f| base.as_ref().and_then(|b| resolve_href_fast(b, &f)))
        .take(16)
        .collect();

    let (next, prev) = link_header
        .zip(served.as_ref())
        .map(|(h, u)| parse_link_header(h, u))
        .unwrap_or_default();

    let json_ld: Vec<Value> = parsed
        .json_ld
        .into_iter()
        .filter_map(|s| serde_json::from_str::<Value>(&s).ok())
        .take(32)
        .collect();

    let canonical = opt(parsed.canonical).and_then(|c| {
        base.as_ref()
            .and_then(|b| resolve_href_fast(b, &c))
            .or(Some(c))
    });
    let image = opt(parsed.image).and_then(|c| {
        base.as_ref()
            .and_then(|b| resolve_href_fast(b, &c))
            .or(Some(c))
    });
    let og_url = opt(parsed.og_url).and_then(|c| {
        base.as_ref()
            .and_then(|b| resolve_href_fast(b, &c))
            .or(Some(c))
    });
    let meta_refresh =
        opt(parsed.meta_refresh).and_then(|c| base.as_ref().and_then(|b| resolve_href_fast(b, &c)));

    let content = parsed.markdown;
    let fp = rc_native::xxh64(content.as_bytes(), 0);
    let sh = rc_native::simhash64(content.as_bytes());
    let chunks = if include_chunks {
        chunk_markdown(&content, 512, 64)
    } else {
        Vec::new()
    };

    Ok(Document {
        url: url.to_string(),
        raw: (mode == ExtractMode::Full).then(|| html.to_string()),
        meta: Meta {
            title: opt(parsed.title),
            description: opt(parsed.description),
            canonical,
            lang: opt(parsed.language),
            author: opt(parsed.author),
            published: opt(parsed.published),
            modified: opt(parsed.modified),
            image,
            site_name: opt(parsed.site_name),
            og_type: opt(parsed.og_type),
            og_url,
            section: opt(parsed.section),
            robots: robots_raw,
            feeds,
            alternates,
            next,
            prev,
            noindex,
            nofollow,
            ..Default::default()
        },
        links,
        follow_links,
        json_ld,
        chunks,
        xxh64: u64_hex(fp),
        simhash64: u64_hex(sh),
        sha256: digest,
        spa_hint,
        truncated: parsed.truncated,
        parse_us: t0.elapsed().as_micros() as u64,
        meta_refresh,
        content,
    })
}

fn link_parts(value: &str, delimiter: char) -> impl Iterator<Item = &str> {
    let (mut quoted, mut escaped, mut target) = (false, false, false);
    value.split(move |c| {
        if escaped {
            escaped = false;
        } else if quoted {
            match c {
                '\\' => escaped = true,
                '"' => quoted = false,
                _ => {}
            }
        } else if target {
            target = c != '>';
        } else if c == '<' {
            target = true;
        } else if c == '"' {
            quoted = true;
        } else {
            return c == delimiter;
        }
        false
    })
}

fn parse_link_header(header: &str, base: &Url) -> (Option<String>, Option<String>) {
    let mut next = None;
    let mut prev = None;
    for part in header.lines().flat_map(|line| link_parts(line, ',')) {
        let Some((target, params)) = part
            .trim()
            .strip_prefix('<')
            .and_then(|s| s.split_once('>'))
        else {
            continue;
        };
        let Some(url) = resolve_href_fast(base, target) else {
            continue;
        };
        for param in link_parts(params, ';') {
            let Some((key, value)) = param.split_once('=') else {
                continue;
            };
            if !key.trim().eq_ignore_ascii_case("rel") {
                continue;
            }
            for rel in value.trim().trim_matches('"').split_ascii_whitespace() {
                if rel.eq_ignore_ascii_case("next") {
                    next = Some(url.clone());
                } else if rel.eq_ignore_ascii_case("prev") {
                    prev = Some(url.clone());
                }
            }
            break;
        }
    }
    (next, prev)
}

/// Renders JSON, quote-aware CSV/TSV, or XML payloads into Markdown.
pub fn render_text_document(
    url: &str,
    content_type: &str,
    body: &str,
    max_bytes: usize,
) -> Document {
    render_text_document_with_chunks(url, content_type, body, max_bytes, false)
}

/// Optionally chunks the final, byte-limited text representation.
pub fn render_text_document_with_chunks(
    url: &str,
    content_type: &str,
    body: &str,
    max_bytes: usize,
    include_chunks: bool,
) -> Document {
    let t0 = std::time::Instant::now();
    let media = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let fenced = |lang: &str, text: &str| -> (String, bool) {
        // Bound the backtick scan to what can actually be emitted.
        let fence = dynamic_fence(utf8_prefix(text, max_bytes));
        let overhead = 2 * fence.len() + lang.len() + 2;
        if overhead > max_bytes {
            return (String::new(), true);
        }
        let budget = max_bytes - overhead;
        (
            format!("{fence}{lang}\n{}\n{fence}", utf8_prefix(text, budget)),
            text.len() > budget,
        )
    };
    let (mut md, mut truncated) = if media == "application/json" || media.ends_with("+json") {
        // Skip pretty-printing large payloads to prevent whitespace amplification.
        let pretty = if body.len() <= 64 * 1024 {
            pretty_print_json_lossless(body, max_bytes.min(body.len().saturating_mul(4).max(4096)))
                .map_or(Cow::Borrowed(body), Cow::Owned)
        } else {
            Cow::Borrowed(body)
        };
        fenced("json", &pretty)
    } else if media == "text/csv" || media == "text/tab-separated-values" || media == "text/tsv" {
        let delim = if media == "text/csv" { ',' } else { '\t' };
        csv_to_markdown(body, delim, max_bytes)
    } else if media == "application/xml" || media == "text/xml" || media.ends_with("+xml") {
        fenced("xml", body)
    } else {
        (
            utf8_prefix(body, max_bytes).to_string(),
            body.len() > max_bytes,
        )
    };

    if md.len() > max_bytes {
        truncated = true;
        md.truncate(utf8_prefix(&md, max_bytes).len());
    }
    let fp = rc_native::xxh64(md.as_bytes(), 0);
    let sh = rc_native::simhash64(md.as_bytes());
    Document {
        url: url.to_string(),
        sha256: sha256_hex(body.as_bytes()),
        xxh64: u64_hex(fp),
        simhash64: u64_hex(sh),
        meta: Meta {
            content_type: Some(content_type.to_string()),
            ..Default::default()
        },
        chunks: if include_chunks {
            chunk_markdown(&md, 512, 64)
        } else {
            Vec::new()
        },
        content: md,
        truncated,
        parse_us: t0.elapsed().as_micros() as u64,
        ..Default::default()
    }
}

fn utf8_prefix(s: &str, max_bytes: usize) -> &str {
    let mut end = max_bytes.min(s.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn dynamic_fence(text: &str) -> String {
    let mut best = 0usize;
    let mut cur = 0usize;
    for b in text.bytes() {
        if b == b'`' {
            cur += 1;
            best = best.max(cur);
        } else {
            cur = 0;
        }
    }
    "`".repeat(best.max(2) + 1)
}

const MAX_CSV_COLS: usize = 128;
const MAX_CSV_ROWS: usize = 500;

/// Re-indents valid JSON verbatim without parsing numbers or reordering keys.
fn pretty_print_json_lossless(body: &str, max_bytes: usize) -> Option<String> {
    serde_json::from_str::<serde::de::IgnoredAny>(body).ok()?;
    let bytes = body.as_bytes();
    let mut out = String::with_capacity(body.len().min(max_bytes));
    let mut depth = 0usize;
    let mut i = 0usize;
    let push_indent = |out: &mut String, depth: usize| {
        for _ in 0..depth {
            out.push_str("  ");
        }
    };
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        match b {
            b'"' => {
                let start = i;
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i = (i + 2).min(bytes.len());
                    } else if bytes[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
                out.push_str(&body[start..i]);
            }
            b'{' | b'[' => {
                out.push(b as char);
                i += 1;
                let mut next = i;
                while next < bytes.len() && bytes[next].is_ascii_whitespace() {
                    next += 1;
                }
                if bytes.get(next) == Some(if b == b'{' { &b'}' } else { &b']' }) {
                    out.push(bytes[next] as char);
                    i = next + 1;
                } else {
                    depth += 1;
                    out.push('\n');
                    push_indent(&mut out, depth);
                }
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                out.push('\n');
                push_indent(&mut out, depth);
                out.push(b as char);
                i += 1;
            }
            b',' => {
                out.push_str(",\n");
                push_indent(&mut out, depth);
                i += 1;
            }
            b':' => {
                out.push_str(": ");
                i += 1;
            }
            _ => {
                let start = i;
                while i < bytes.len()
                    && !bytes[i].is_ascii_whitespace()
                    && !matches!(bytes[i], b',' | b'}' | b']' | b':' | b'{' | b'[' | b'"')
                {
                    i += 1;
                }
                out.push_str(&body[start..i]);
            }
        }
        if out.len() > max_bytes {
            return None;
        }
    }
    Some(out)
}

fn push_escaped_cell(out: &mut String, cell: &str) {
    let s = cell.trim();
    out.push(' ');
    if s.contains('|') {
        for ch in s.chars() {
            if ch == '|' {
                out.push_str("\\|");
            } else {
                out.push(ch);
            }
        }
    } else {
        out.push_str(s);
    }
    out.push_str(" |");
}

fn csv_to_markdown(body: &str, delim: char, max_bytes: usize) -> (String, bool) {
    let mut out = String::new();
    let mut cols = 0usize;
    let mut row_count = 0usize;
    let mut truncated = false;

    let mut cells: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut field_start = true;
    let mut saw_quote_or_delim = false;
    let mut chars = body.chars().peekable();

    let mut emit_record = |row: &mut Vec<String>, saw_special: bool| -> bool {
        if !saw_special && row.len() == 1 && row[0].trim().is_empty() {
            row.clear();
            return true;
        }
        row_count += 1;
        if row_count > MAX_CSV_ROWS {
            truncated = true;
            row.clear();
            return false;
        }
        if row_count == 1 {
            cols = row.len().min(MAX_CSV_COLS);
            truncated |= row.len() > cols;
            if cols == 0 {
                row.clear();
                return false;
            }
            out.push('|');
            for cell in row.iter().take(cols) {
                push_escaped_cell(&mut out, cell);
                if out.len() > max_bytes {
                    truncated = true;
                    row.clear();
                    return false;
                }
            }
            out.push('\n');
            out.push('|');
            for _ in 0..cols {
                out.push_str(" --- |");
            }
            out.push('\n');
        } else {
            if out.len() > max_bytes {
                truncated = true;
                row.clear();
                return false;
            }
            out.push('|');
            truncated |= row.len() > cols;
            for i in 0..cols {
                let cell = row.get(i).map(String::as_str).unwrap_or("");
                push_escaped_cell(&mut out, cell);
                if out.len() > max_bytes {
                    truncated = true;
                    row.clear();
                    return false;
                }
            }
            out.push('\n');
        }
        row.clear();
        if out.len() > max_bytes {
            truncated = true;
            return false;
        }
        true
    };

    while let Some(c) = chars.next() {
        if in_quotes {
            match c {
                '"' => {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                        cur.push('"');
                    } else {
                        in_quotes = false;
                    }
                }
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    cur.push_str("<br>");
                }
                '\n' => cur.push_str("<br>"),
                _ => cur.push(c),
            }
        } else if c == '"' && field_start {
            in_quotes = true;
            field_start = false;
            saw_quote_or_delim = true;
        } else if c == delim {
            if cells.len() < MAX_CSV_COLS {
                cells.push(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
            field_start = true;
            saw_quote_or_delim = true;
        } else if c == '\r' || c == '\n' {
            if c == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
            }
            cells.push(std::mem::take(&mut cur));
            let keep_going = emit_record(&mut cells, saw_quote_or_delim);
            field_start = true;
            saw_quote_or_delim = false;
            if !keep_going {
                drop(emit_record);
                return (out, truncated);
            }
        } else {
            cur.push(c);
            field_start = false;
        }
    }

    if !cur.is_empty() || !cells.is_empty() || saw_quote_or_delim {
        cells.push(cur);
        emit_record(&mut cells, saw_quote_or_delim);
    }
    drop(emit_record);

    (out, truncated)
}

fn count_utf8_classes(text: &str) -> (usize, usize) {
    let mut ascii = 0usize;
    let mut non_ascii = 0usize;
    // Byte-wide counters vectorize; 255-byte blocks keep them from overflowing.
    for block in text.as_bytes().chunks(255) {
        let (mut a, mut n) = (0u8, 0u8);
        for &b in block {
            a += u8::from(b < 0x80);
            n += u8::from(b >= 0xC0);
        }
        ascii += usize::from(a);
        non_ascii += usize::from(n);
    }
    (ascii, non_ascii)
}

fn tokens_from_counts(ascii: usize, non_ascii: usize) -> usize {
    ascii.div_ceil(4) + (non_ascii * 2).div_ceil(3)
}

pub fn estimate_tokens(text: &str) -> usize {
    let (ascii, non_ascii) = count_utf8_classes(text);
    tokens_from_counts(ascii, non_ascii).max(usize::from(!text.trim().is_empty()))
}

/// Same as `str::trim`, skipping the Unicode walk when both ends are visible ASCII.
fn trim_line(s: &str) -> &str {
    match s.as_bytes() {
        [] => s,
        [first, .., last] if first.is_ascii_graphic() && last.is_ascii_graphic() => s,
        _ => s.trim(),
    }
}

fn heading_level(trimmed: &str) -> Option<usize> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    ((1..=6).contains(&hashes)
        && trimmed
            .as_bytes()
            .get(hashes)
            .is_some_and(u8::is_ascii_whitespace))
    .then_some(hashes)
}

fn is_list_item(trimmed: &str) -> bool {
    if trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ ") {
        return true;
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0
        && matches!(
            trimmed.as_bytes().get(digits..digits + 2),
            Some(b". " | b") ")
        )
}

fn is_table_separator(trimmed: &str) -> bool {
    let inner = trimmed.trim().trim_matches('|');
    !inner.is_empty()
        && inner.contains('-')
        && inner
            .bytes()
            .all(|b| matches!(b, b'-' | b':' | b'|' | b' ' | b'\t'))
}

struct Block<'a> {
    path_id: usize,
    kind: ChunkKind,
    text: Cow<'a, str>,
    counts: (usize, usize),
}

fn wrap_fenced_chunk<'a>(
    open_line: &str,
    body: &str,
    close_fence: &str,
    path_id: usize,
    counts: (usize, usize),
) -> Block<'a> {
    let mut text = String::with_capacity(open_line.len() + body.len() + close_fence.len() + 2);
    text.push_str(open_line);
    text.push('\n');
    if !body.is_empty() {
        text.push_str(body);
        text.push('\n');
    }
    text.push_str(close_fence);
    Block {
        path_id,
        kind: ChunkKind::Code,
        text: Cow::Owned(text),
        counts,
    }
}

fn push_code_blocks<'a>(
    blocks: &mut Vec<Block<'a>>,
    path_id: usize,
    raw_block: &'a str,
    open_line: &str,
    width: usize,
    body: &str,
    target: usize,
) {
    let counts = count_utf8_classes(raw_block);
    if tokens_from_counts(counts.0, counts.1) <= target {
        blocks.push(Block {
            path_id,
            kind: ChunkKind::Code,
            text: Cow::Borrowed(raw_block),
            counts,
        });
        return;
    }

    let close_fence = &open_line[..width];
    let (open_a, open_n) = count_utf8_classes(open_line);
    let base_a = open_a + width + 2;
    let base_n = open_n;
    // Keep repeated fences from outweighing the body on long info strings.
    let target = target.max(2 * tokens_from_counts(base_a, base_n));

    if body.is_empty() {
        let counts = (base_a - 1, base_n);
        blocks.push(wrap_fenced_chunk(
            open_line,
            "",
            close_fence,
            path_id,
            counts,
        ));
        return;
    }

    let mut cur_body = String::new();
    let mut cur_a = 0usize;
    let mut cur_n = 0usize;

    for raw_line in body.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let (la, ln) = count_utf8_classes(line);
        let sep = usize::from(!cur_body.is_empty());
        let next_tokens = tokens_from_counts(base_a + cur_a + sep + la, base_n + cur_n + ln);

        if !cur_body.is_empty() && next_tokens > target {
            blocks.push(wrap_fenced_chunk(
                open_line,
                &cur_body,
                close_fence,
                path_id,
                (base_a + cur_a, base_n + cur_n),
            ));
            cur_body.clear();
            cur_a = 0;
            cur_n = 0;
        }

        if cur_body.is_empty() && tokens_from_counts(base_a + la, base_n + ln) > target {
            // Split an oversized single line on char boundaries to keep every chunk bounded.
            let mut start = 0usize;
            while start < line.len() {
                let mut end = start;
                let mut seg_a = 0usize;
                let mut seg_n = 0usize;
                for (off, ch) in line[start..].char_indices() {
                    let ca = usize::from(ch.is_ascii());
                    let cn = usize::from(!ch.is_ascii());
                    let next_end = start + off + ch.len_utf8();
                    if end > start
                        && tokens_from_counts(base_a + seg_a + ca, base_n + seg_n + cn) > target
                    {
                        break;
                    }
                    end = next_end;
                    seg_a += ca;
                    seg_n += cn;
                }
                blocks.push(wrap_fenced_chunk(
                    open_line,
                    &line[start..end],
                    close_fence,
                    path_id,
                    (base_a + seg_a, base_n + seg_n),
                ));
                start = end;
            }
            continue;
        }

        if !cur_body.is_empty() {
            cur_body.push('\n');
            cur_a += 1;
        }
        cur_body.push_str(line);
        cur_a += la;
        cur_n += ln;
    }

    if !cur_body.is_empty() {
        blocks.push(wrap_fenced_chunk(
            open_line,
            &cur_body,
            close_fence,
            path_id,
            (base_a + cur_a, base_n + cur_n),
        ));
    }
}

fn push_table_blocks<'a>(
    blocks: &mut Vec<Block<'a>>,
    path_id: usize,
    raw_block: &'a str,
    target: usize,
) {
    let counts = count_utf8_classes(raw_block);
    if tokens_from_counts(counts.0, counts.1) <= target {
        blocks.push(Block {
            path_id,
            kind: ChunkKind::Table,
            text: Cow::Borrowed(raw_block),
            counts,
        });
        return;
    }

    let mut rows = raw_block.lines();
    let mut probe = rows.clone();
    let mut prefix = String::new();
    if let (Some(header), Some(separator)) = (probe.next(), probe.next())
        && is_table_separator(separator)
        && probe.clone().next().is_some()
    {
        prefix = format!("{header}\n{separator}\n");
        rows = probe;
    }
    let (pre_a, pre_n) = count_utf8_classes(&prefix);
    // Reserve at least as much space for data as for the repeated header.
    let target = target.max(2 * tokens_from_counts(pre_a, pre_n));
    let mut text = String::new();
    let (mut a, mut n) = (pre_a, pre_n);
    for row in rows {
        let (ra, rn) = count_utf8_classes(row);
        if !text.is_empty() && tokens_from_counts(a + 1 + ra, n + rn) > target {
            blocks.push(Block {
                path_id,
                kind: ChunkKind::Table,
                text: Cow::Owned(std::mem::take(&mut text)),
                counts: (a, n),
            });
            (a, n) = (pre_a, pre_n);
        }
        if text.is_empty() {
            text.push_str(&prefix);
        } else {
            text.push('\n');
            a += 1;
        }
        text.push_str(row);
        a += ra;
        n += rn;
    }
    if !text.is_empty() {
        blocks.push(Block {
            path_id,
            kind: ChunkKind::Table,
            text: Cow::Owned(text),
            counts: (a, n),
        });
    }
}

/// Splits Markdown at block boundaries with a soft token target.
pub fn chunk_markdown(markdown: &str, target_tokens: usize, overlap_tokens: usize) -> Vec<Chunk> {
    let target = target_tokens.max(32);
    let overlap = overlap_tokens.min(target / 2);

    // Intern heading paths by snapshot index to avoid cloning `Vec<String>` per block.
    let mut heading_stack: Vec<(usize, &str)> = Vec::new();
    let mut heading_paths: Vec<Vec<String>> = vec![Vec::new()];
    let mut cur_path_id = 0usize;

    let mut blocks: Vec<Block<'_>> = Vec::new();

    let bytes = markdown.as_bytes();
    let mut pos = 0usize;
    let next_line = |p: &mut usize| -> Option<&str> {
        if *p >= bytes.len() {
            return None;
        }
        let start = *p;
        let end = memchr::memchr(b'\n', &bytes[start..]).map_or(bytes.len(), |rel| start + rel);
        *p = (end + 1).min(bytes.len());
        let line = &markdown[start..end];
        Some(line.strip_suffix('\r').unwrap_or(line))
    };

    while pos < bytes.len() {
        let line_start = pos;
        let Some(line) = next_line(&mut pos) else {
            break;
        };
        let t = trim_line(line);
        if t.is_empty() {
            continue;
        }
        if let Some(hashes) = heading_level(t) {
            let title = t[hashes..].trim();
            while heading_stack.last().is_some_and(|(l, _)| *l >= hashes) {
                heading_stack.pop();
            }
            heading_stack.push((hashes, title));
            cur_path_id = heading_paths.len();
            heading_paths.push(
                heading_stack
                    .iter()
                    .map(|(_, s)| (*s).to_string())
                    .collect(),
            );
            blocks.push(Block {
                path_id: cur_path_id,
                kind: ChunkKind::Prose,
                text: Cow::Borrowed(line),
                counts: count_utf8_classes(line),
            });
            continue;
        }
        if t.starts_with("```") || t.starts_with("~~~") {
            let marker = t.as_bytes()[0];
            let width = t.bytes().take_while(|&b| b == marker).count();
            let body_start = pos;
            let mut end = pos;
            let mut close_start = None;
            while pos < bytes.len() {
                let save = pos;
                let Some(next) = next_line(&mut pos) else {
                    break;
                };
                end = pos;
                let close = trim_line(next);
                if close.len() >= width && close.bytes().all(|b| b == marker) {
                    close_start = Some(save);
                    break;
                }
            }
            let text = markdown[line_start..end].trim_end_matches(['\n', '\r']);
            let body_end = close_start.unwrap_or(end).max(body_start);
            let body = markdown[body_start..body_end].trim_end_matches(['\n', '\r']);
            push_code_blocks(&mut blocks, cur_path_id, text, t, width, body, target);
            continue;
        }
        let kind = if t.starts_with('|') {
            ChunkKind::Table
        } else if is_list_item(t) {
            ChunkKind::List
        } else {
            ChunkKind::Prose
        };
        let mut end = pos;
        while pos < bytes.len() {
            let save = pos;
            let Some(next) = next_line(&mut pos) else {
                break;
            };
            let nt = trim_line(next);
            if nt.is_empty()
                || nt.starts_with("```")
                || nt.starts_with("~~~")
                || heading_level(nt).is_some()
            {
                pos = save;
                break;
            }
            let same_kind = match kind {
                ChunkKind::Table => nt.starts_with('|'),
                ChunkKind::List => {
                    !nt.starts_with('|') && (is_list_item(nt) || next.starts_with([' ', '\t']))
                }
                ChunkKind::Prose => !nt.starts_with('|') && !is_list_item(nt),
                ChunkKind::Code | ChunkKind::Mixed => true,
            };
            if !same_kind {
                pos = save;
                break;
            }
            end = pos;
        }
        let text = markdown[line_start..end].trim_end_matches(['\n', '\r']);
        if kind == ChunkKind::Table {
            push_table_blocks(&mut blocks, cur_path_id, text, target);
        } else {
            blocks.push(Block {
                path_id: cur_path_id,
                kind,
                text: Cow::Borrowed(text),
                counts: count_utf8_classes(text),
            });
        }
    }

    let mut chunks = Vec::new();
    let mut i = 0;
    while i < blocks.len() {
        let path_id = blocks[i].path_id;
        let mut j = i + 1;
        let (mut ascii, mut non_ascii) = blocks[i].counts;
        let mut cap = blocks[i].text.len();
        let mut kind = blocks[i].kind;
        while j < blocks.len() && blocks[j].path_id == path_id {
            let block = &blocks[j];
            let (a, n) = block.counts;
            if tokens_from_counts(ascii + 2 + a, non_ascii + n) > target {
                break;
            }
            ascii += 2 + a;
            non_ascii += n;
            cap += block.text.len() + 2;
            if block.kind != kind {
                kind = ChunkKind::Mixed;
            }
            j += 1;
        }
        let mut text = if j == i + 1 {
            std::mem::take(&mut blocks[i].text).into_owned()
        } else {
            let mut joined = String::with_capacity(cap);
            joined.push_str(&blocks[i].text);
            joined
        };
        for block in &blocks[i + 1..j] {
            text.push_str("\n\n");
            text.push_str(&block.text);
        }
        let id = chunk_id(rc_native::xxh64(text.as_bytes(), i as u64));
        let mut next = j;
        if overlap > 0 && blocks.get(j).is_some_and(|b| b.path_id == path_id) {
            let (mut carry_a, mut carry_n) = (0, 0);
            while next > i + 1 {
                let prev = next - 1;
                let (a, n) = blocks[prev].counts;
                carry_a += a + 2 * usize::from(next < j);
                carry_n += n;
                if tokens_from_counts(carry_a, carry_n) > overlap {
                    break;
                }
                next = prev;
            }
        }
        // Path ids only increase, so a section's last chunk can take its path.
        let headings = if blocks.get(next).is_some_and(|b| b.path_id == path_id) {
            heading_paths[path_id].clone()
        } else {
            std::mem::take(&mut heading_paths[path_id])
        };
        chunks.push(Chunk {
            id,
            index: chunks.len(),
            headings,
            kind,
            tokens_est: tokens_from_counts(ascii, non_ascii),
            text,
        });
        i = next;
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_handles_quoted_commas_and_pipes() {
        let csv = "name,note\n\"alpha, beta\",x|y\n\ngamma,\"he said \"\"hi\"\"\"\n";
        let (md, truncated) = csv_to_markdown(csv, ',', 1024 * 1024);
        assert!(!truncated);
        assert!(md.contains("| alpha, beta | x\\|y |"), "{md}");
        assert!(md.contains("| gamma | he said \"hi\" |"), "{md}");
    }

    #[test]
    fn csv_handles_embedded_newlines_and_row_limit_truncation() {
        let csv = "col1,col2\n\"line1\nline2\",\"r1\r\nr2\"\n\"a\"\"b\",c|d\n";
        let doc =
            render_text_document("https://example.com/data.csv", "text/csv", csv, 1024 * 1024);
        assert!(!doc.truncated);
        assert!(
            doc.content.contains("| line1<br>line2 | r1<br>r2 |"),
            "{}",
            doc.content
        );
        assert!(doc.content.contains("| a\"b | c\\|d |"), "{}", doc.content);

        let mut big_csv = String::from("id,val\n");
        for i in 0..500 {
            big_csv.push_str(&format!("{i},v{i}\n"));
        }
        let exact = render_text_document(
            "https://example.com/500.csv",
            "text/csv",
            &big_csv,
            1024 * 1024,
        );
        assert!(
            exact.truncated,
            "501 total rows (header + 500) exceeds 500-row cap"
        );

        let mut exact_500 = String::from("id,val\n");
        for i in 0..499 {
            exact_500.push_str(&format!("{i},v{i}\n"));
        }
        let not_trunc = render_text_document(
            "https://example.com/499.csv",
            "text/csv",
            &exact_500,
            1024 * 1024,
        );
        assert!(!not_trunc.truncated);
    }

    #[test]
    fn oversized_code_block_splits_with_balanced_fences() {
        for (open, close) in [("```rust", "```"), ("~~~~python", "~~~~")] {
            let mut md = format!("{open}\n");
            for i in 0..40 {
                md.push_str(&format!("let var_{i} = \"value_{i}_payload_data\";\n"));
            }
            md.push_str(close);

            let chunks = chunk_markdown(&md, 40, 0);
            assert!(
                chunks.len() > 1,
                "expected multiple chunks, got {}",
                chunks.len()
            );
            for c in &chunks {
                assert_eq!(c.kind, ChunkKind::Code);
                assert!(
                    c.tokens_est <= 40,
                    "chunk exceeded target: {}",
                    c.tokens_est
                );
                assert!(
                    c.text.starts_with(open),
                    "missing opening fence: {}",
                    c.text
                );
                assert!(
                    c.text.ends_with(&format!("\n{close}")),
                    "missing closing fence: {}",
                    c.text
                );
            }
        }
    }

    #[test]
    fn oversized_table_splits_with_repeated_headers() {
        let mut md = String::from("| id | description |\n| --- | --- |\n");
        for i in 0..30 {
            md.push_str(&format!("| {i} | row item payload number {i} |\n"));
        }

        let chunks = chunk_markdown(&md, 40, 0);
        assert!(
            chunks.len() > 1,
            "expected multiple chunks, got {}",
            chunks.len()
        );
        for c in &chunks {
            assert_eq!(c.kind, ChunkKind::Table);
            assert!(
                c.tokens_est <= 40,
                "chunk exceeded target: {}",
                c.tokens_est
            );
            let mut lines = c.text.lines();
            assert_eq!(lines.next(), Some("| id | description |"));
            assert_eq!(lines.next(), Some("| --- | --- |"));
            assert!(lines.next().is_some(), "expected at least one data row");
        }
    }

    #[test]
    fn paragraph_followed_by_table_or_list_without_blank_line() {
        // Force table/list into their own chunk after paragraph by sizing target tightly.
        let para = "This introductory paragraph contains enough words and characters to exceed twenty-five estimated tokens on its own right here.";
        let table = "| A | B |\n| --- | --- |\n| 1 | 2 |\n| 3 | 4 |";
        let md_table = format!("{para}\n{table}");
        let chunks = chunk_markdown(&md_table, 32, 0);
        assert_eq!(chunks.len(), 2, "chunks: {chunks:?}");
        assert_eq!(chunks[0].kind, ChunkKind::Prose);
        assert_eq!(chunks[1].kind, ChunkKind::Table);
        assert_eq!(chunks[1].text, table);

        let list = "- first item\n- second item\n- third item";
        let md_list = format!("{para}\n{list}");
        let chunks = chunk_markdown(&md_list, 32, 0);
        assert_eq!(chunks.len(), 2, "chunks: {chunks:?}");
        assert_eq!(chunks[0].kind, ChunkKind::Prose);
        assert_eq!(chunks[1].kind, ChunkKind::List);
        assert_eq!(chunks[1].text, list);

        // Even when merged within one chunk, block split yields Mixed rather than Prose.
        let small = "Intro line.\n- item a\n- item b";
        let merged = chunk_markdown(small, 512, 0);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].kind, ChunkKind::Mixed);
    }

    #[test]
    fn nofollow_then_followable_raw_href_stays_in_follow_links() {
        let html = r#"<html><body>
            <a href="/x" rel="nofollow">NF</a>
            <a href="/x">Follow</a>
            <a href="/y" rel="nofollow">Only NF</a>
        </body></html>"#;
        let doc = parse_html_document("https://example.com/", html, ParseOpts::default()).unwrap();
        assert_eq!(
            doc.links,
            vec![
                "https://example.com/x".to_string(),
                "https://example.com/y".to_string()
            ]
        );
        assert_eq!(doc.follow_links, vec!["https://example.com/x".to_string()]);
    }

    #[test]
    fn link_limits_are_independent_after_nofollow() {
        use std::fmt::Write;
        let mut html = String::from("<a href='/skip' rel='nofollow'>skip</a>");
        for i in 0..2_002 {
            write!(html, "<a href='/{i}'>{i}</a>").unwrap();
        }
        let doc = parse_html_document("https://example.com/", &html, ParseOpts::default()).unwrap();
        assert_eq!((doc.links.len(), doc.follow_links.len()), (2_000, 2_000));
        assert_eq!(doc.links[0], "https://example.com/skip");
        assert_eq!(doc.links[1..], doc.follow_links[..1_999]);
        assert_eq!(doc.follow_links[1_999], "https://example.com/1999");
    }

    #[test]
    fn resolve_href_fast_matches_url_norm() {
        let bases = [
            "https://example.com/dir/page.html?x=1#top",
            "http://example.com:8080/a/b/",
        ];
        let hrefs = [
            "",
            "   ",
            "#sec",
            "javascript:void(0)",
            "JAVASCRIPT:alert(1)",
            "mailto:test@example.com",
            "tel:+1234",
            "data:text/plain,hi",
            "/guide/rust-2026.html",
            "/a/b/../c",
            "/a/./b",
            "/.well-known/security.txt",
            "//other.org/path",
            "sub/page?utm_source=x&keep=1#frag",
            "https://Example.COM:443/foo?fbclid=1",
            "https://example.org/?a=%20%2f&bare&x=~",
        ];
        for b in bases {
            let base = Url::parse(b).unwrap();
            for h in hrefs {
                assert_eq!(
                    resolve_href_fast(&base, h),
                    crate::url_norm::resolve_href(&base, h),
                    "mismatch for base={b} href={h}"
                );
            }
        }
    }

    #[test]
    fn verbatim_links_match_url_norm_on_generated_hrefs() {
        const PARTS: &[&str] = &[
            "https://",
            "http://",
            "HTTPS://",
            "//",
            "/",
            "../",
            "./",
            "..",
            ".",
            "a",
            "B",
            "0x7f",
            "127.1",
            "example.com",
            "Example.org",
            "xn--p1ai",
            "a--b.com",
            "-a.com",
            "a-.com",
            "a..b",
            "com.",
            ":80",
            ":443",
            ":",
            "@",
            "user",
            "?",
            "#",
            "&",
            "=",
            "utm_source",
            "fbclid",
            "%2e",
            "%2E",
            "%20",
            "%",
            "%zz",
            "x",
            "'",
            "\"",
            "<",
            "|",
            "^",
            "`",
            "{",
            "\\",
            " ",
            "\t",
            "~",
            "$",
            "*",
            "+",
            ",",
            ";",
            "!",
            "(",
            ")",
            "_",
            "é",
            "日本",
        ];
        let bases = [
            "https://example.com/dir/page.html?x=1#top",
            "http://example.com:8080/a/b/",
            "https://example.com",
            "https://user:pw@example.com/a/",
            "https://example.com/a//b//",
            "file:///tmp/x",
        ]
        .map(|b| Url::parse(b).unwrap());
        let mut state = 0x2026_1227_u64;
        let mut next = |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % n as u64) as usize
        };
        let mut verbatim = 0;
        for _ in 0..50_000 {
            let len = 1 + next(7);
            let href: String = (0..len).map(|_| PARTS[next(PARTS.len())]).collect();
            for base in &bases {
                assert_eq!(
                    resolve_href_fast(base, &href),
                    crate::url_norm::resolve_href(base, &href),
                    "mismatch for base={base} href={href:?}"
                );
                verbatim += usize::from(resolve_verbatim(base, href.trim()).is_some());
            }
        }
        assert!(verbatim > 5_000, "fast path barely exercised: {verbatim}");
    }

    #[test]
    fn merged_blocks_count_separators_and_round_once() {
        for paragraph in ["abcd", "あ", "aあ", "abcdあいう"] {
            let input = [paragraph; 96].join("\n\n");
            for overlap in [0, 8, 16] {
                let chunks = chunk_markdown(&input, 32, overlap);
                assert!(chunks.len() > 1);
                for chunk in &chunks {
                    assert_eq!(chunk.tokens_est, estimate_tokens(&chunk.text));
                    assert!(chunk.tokens_est <= 32);
                }
                if overlap == 0 {
                    assert_eq!(
                        chunks
                            .iter()
                            .map(|c| c.text.as_str())
                            .collect::<Vec<_>>()
                            .join("\n\n"),
                        input
                    );
                }
            }
        }
    }

    #[test]
    fn long_fences_and_table_headers_do_not_multiply_output() {
        let label = "x".repeat(1024);
        let code = "日".repeat(2048);
        let rows = "| v |\r\n".repeat(1024);
        for (md, needle, expected) in [
            (format!("```{label}\n{code}\n```"), "日", 2048),
            (format!("| {label} |\r\n| --- |\r\n{rows}"), "| v |", 1024),
        ] {
            let chunks = chunk_markdown(&md, 32, 0);
            assert!(chunks.len() > 1);
            assert!(chunks.iter().map(|c| c.text.len()).sum::<usize>() < 4 * md.len());
            assert_eq!(
                chunks
                    .iter()
                    .map(|c| c.text.matches(needle).count())
                    .sum::<usize>(),
                expected
            );
            for chunk in chunks {
                assert_eq!(chunk.tokens_est, estimate_tokens(&chunk.text));
                assert!(chunk.text.contains(&label));
            }
        }
    }

    #[test]
    fn chunk_token_counts_match_their_text() {
        let rows = "| あ | b |\n".repeat(40);
        let code = "let x = 1; // あ\n".repeat(40);
        let long = "z".repeat(400);
        for md in [
            format!("# H\n\n| a | b |\n| --- | --- |\n{rows}"),
            rows.clone(),
            format!("```rs\n{code}{long}\n```"),
            format!("```{long}\n```"),
        ] {
            let chunks = chunk_markdown(&md, 32, 0);
            assert!(!chunks.is_empty());
            for c in chunks {
                assert_eq!(c.tokens_est, estimate_tokens(&c.text), "{}", c.text);
            }
        }
    }

    #[test]
    fn truncated_fences_stay_balanced() {
        for media in ["application/json", "text/xml"] {
            for cap in 0..35 {
                let d = render_text_document("", media, &"あ".repeat(32), cap);
                assert!(d.truncated && d.content.len() <= cap);
                assert!(
                    d.content.is_empty()
                        || (d.content.starts_with("```") && d.content.ends_with("\n```"))
                );
                if cap >= 16 {
                    assert!(d.content.contains('あ'));
                }
            }
        }
    }
    #[test]
    fn scoped_robots_headers() {
        for (header, index, follow) in [
            ("googlebot: noindex, nofollow", false, false),
            ("googlebot: none, RustCrawl: noindex", true, false),
            ("*: nofollow, googlebot: none", false, true),
            ("none", true, true),
            ("noindexing", false, false),
            ("googlebot: noindex\nnofollow", false, true),
        ] {
            for mode in [ExtractMode::Text, ExtractMode::Markdown] {
                let doc = parse_html_document(
                    "https://example.com/",
                    "<p>text</p>",
                    ParseOpts {
                        mode,
                        x_robots_tag: Some(header),
                        ..Default::default()
                    },
                )
                .unwrap();
                assert_eq!((doc.meta.noindex, doc.meta.nofollow), (index, follow));
            }
        }
    }
    #[test]
    fn short_fences_do_not_end_code() {
        for c in ["`", "~"] {
            let input = "````js\n```\n# still code\n`````".replace('`', c);
            let chunks = chunk_markdown(&input, 32, 0);
            assert_eq!(chunks.len(), 1);
            assert_eq!(chunks[0].kind, ChunkKind::Code);
            assert_eq!(chunks[0].text, input);
        }
    }
    #[test]
    fn rich_meta_propagated_to_document() {
        let html = r#"<!doctype html><html><head>
            <title>Article</title>
            <meta property="og:site_name" content="RustCrawl News">
            <meta property="og:type" content="article">
            <meta property="og:url" content="/posts/launch">
            <meta property="article:section" content="Engineering">
        </head><body><main><header><h1>Article</h1></header><p>Body</p></main></body></html>"#;
        let doc = parse_html_document(
            "https://example.com/posts/launch",
            html,
            ParseOpts::default(),
        )
        .unwrap();
        assert_eq!(doc.meta.site_name.as_deref(), Some("RustCrawl News"));
        assert_eq!(doc.meta.og_type.as_deref(), Some("article"));
        assert_eq!(
            doc.meta.og_url.as_deref(),
            Some("https://example.com/posts/launch")
        );
        assert_eq!(doc.meta.section.as_deref(), Some("Engineering"));
        assert!(doc.content.contains("# Article"));
    }

    #[test]
    fn json_bigints_csv_truncation_link_headers_and_text_chunks() {
        let big = r#"{"name":"a","id":123456789012345678901234567890,"exp":1e5,"u":"\u00e9"}"#;
        let json_doc = render_text_document_with_chunks(
            "https://example.com/n",
            "application/json",
            big,
            4096,
            true,
        );
        assert!(
            json_doc
                .content
                .contains("  \"name\": \"a\",\n  \"id\": 123456789012345678901234567890,")
        );
        assert!(json_doc.content.contains("\"exp\": 1e5"));
        assert!(json_doc.content.contains("\"u\": \"\\u00e9\""));
        assert!(!json_doc.chunks.is_empty());

        let header = (0..129)
            .map(|i| format!("c{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let row = (0..129)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let csv_doc = render_text_document(
            "https://example.com/c.csv",
            "text/csv",
            &format!("{header}\n{row}"),
            64 * 1024,
        );
        assert!(csv_doc.truncated);

        let doc = parse_html_document(
            "https://example.com/docs/page",
            "<p>ok</p>",
            ParseOpts {
                mode: ExtractMode::Text,
                include_chunks: true,
                x_robots_tag: Some("index, follow, max-image-preview:none"),
                link_header: Some(r#"</before>; rel="prev", </items?ids=1,2>; rel="next""#),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!doc.meta.noindex && !doc.meta.nofollow);
        assert_eq!(doc.meta.prev.as_deref(), Some("https://example.com/before"));
        assert_eq!(
            doc.meta.next.as_deref(),
            Some("https://example.com/items?ids=1,2")
        );
        assert!(!doc.chunks.is_empty());
    }
}
