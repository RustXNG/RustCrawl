//! Document model backed by `rc-native`'s zero-DOM C11+ASM engine plus non-HTML renderers.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use url::Url;

use crate::error::{Error, Result};
use crate::url_norm::resolve_href;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtractMode {
    /// Zero-DOM single-pass Markdown, metadata, links, and JSON-LD.
    #[default]
    Markdown,
    /// Ultra-fast plain text strip without Markdown formatting.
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

fn opt(s: String) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_string())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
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

/// Parses HTML in a single linear pass using the C11 + AVX2 zero-DOM engine.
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
    if mode == ExtractMode::Text {
        let (text, truncated) = rc_native::strip_html_fast(html, cap);
        let fp = rc_native::xxh64(text.as_bytes(), 0);
        let sh = rc_native::simhash64(text.as_bytes());
        return Ok(Document {
            url: url.to_string(),
            content: text,
            raw: None,
            meta: Meta {
                robots: x_robots_tag.map(str::to_owned),
                noindex: header_noindex,
                nofollow: header_nofollow,
                ..Default::default()
            },
            links: Vec::new(),
            follow_links: Vec::new(),
            json_ld: Vec::new(),
            chunks: Vec::new(),
            xxh64: format!("{fp:016x}"),
            simhash64: format!("{sh:016x}"),
            sha256: digest,
            spa_hint: false,
            truncated,
            parse_us: t0.elapsed().as_micros() as u64,
            meta_refresh: None,
        });
    }

    let parsed = rc_native::parse_html_to_doc(html, only_main, cap)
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

    let mut seen_raw: HashSet<&str> = HashSet::with_capacity(parsed.links.len().min(512));
    let mut seen_resolved: HashMap<String, bool> = HashMap::new();
    let mut links = Vec::with_capacity(parsed.links.len().min(512));
    let mut follow_links = Vec::with_capacity(parsed.links.len().min(512));
    for (nf, raw_href) in &parsed.links {
        if links.len() >= 2_000 && (*nf || follow_links.len() >= 2_000) {
            break;
        }
        // Skip duplicate raw hrefs before calling `Url::join` (major speedup on repetitive pages).
        if !seen_raw.insert(raw_href.as_str()) {
            continue;
        }
        let Some(resolved) = base.as_ref().and_then(|b| resolve_href(b, raw_href)) else {
            continue;
        };
        if resolved.is_empty() {
            continue;
        }
        match seen_resolved.get_mut(&resolved) {
            None => {
                if links.len() < 2_000 {
                    links.push(resolved.clone());
                }
                if !*nf && follow_links.len() < 2_000 {
                    follow_links.push(resolved.clone());
                }
                seen_resolved.insert(resolved, !*nf);
            }
            Some(already_follow) if !*nf && !*already_follow => {
                *already_follow = true;
                if follow_links.len() < 2_000 {
                    follow_links.push(resolved);
                }
            }
            Some(_) => {}
        }
    }

    let noindex = parsed.noindex || header_noindex;
    let nofollow = parsed.nofollow || header_nofollow;
    let robots_raw = opt(parsed.robots).or_else(|| x_robots_tag.map(str::to_owned));
    if nofollow {
        follow_links.clear();
    }

    let mut alternates = BTreeMap::new();
    for (lang, href) in parsed.alternates {
        if let Some(resolved) = base.as_ref().and_then(|b| resolve_href(b, &href)) {
            alternates.entry(lang).or_insert(resolved);
        }
    }
    let feeds = parsed
        .feeds
        .into_iter()
        .filter_map(|f| base.as_ref().and_then(|b| resolve_href(b, &f)))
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

    let canonical = opt(parsed.canonical)
        .and_then(|c| base.as_ref().and_then(|b| resolve_href(b, &c)).or(Some(c)));
    let image =
        opt(parsed.image).and_then(|c| base.as_ref().and_then(|b| resolve_href(b, &c)).or(Some(c)));
    let meta_refresh =
        opt(parsed.meta_refresh).and_then(|c| base.as_ref().and_then(|b| resolve_href(b, &c)));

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
        xxh64: format!("{fp:016x}"),
        simhash64: format!("{sh:016x}"),
        sha256: digest,
        spa_hint,
        truncated: parsed.truncated,
        parse_us: t0.elapsed().as_micros() as u64,
        meta_refresh,
        content,
    })
}

fn parse_link_header(header: &str, base: &Url) -> (Option<String>, Option<String>) {
    let mut next = None;
    let mut prev = None;
    for part in header.split(',') {
        let Some((target, rest)) = part.split_once(';') else {
            continue;
        };
        let target = target.trim().trim_start_matches('<').trim_end_matches('>');
        let Some(url) = resolve_href(base, target) else {
            continue;
        };
        let lower = rest.to_ascii_lowercase();
        if lower.contains("rel=\"next\"") || lower.contains("rel=next") {
            next = Some(url);
        } else if lower.contains("rel=\"prev\"") || lower.contains("rel=prev") {
            prev = Some(url);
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
    let t0 = std::time::Instant::now();
    let media = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let mut truncated = false;
    let mut fenced = |lang: &str, text: &str| {
        let fence = dynamic_fence(text);
        let overhead = 2 * fence.len() + lang.len() + 2;
        let budget = max_bytes.saturating_sub(overhead);
        truncated = overhead > max_bytes || text.len() > budget;
        if overhead > max_bytes {
            return String::new();
        }
        let mut end = budget.min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        format!("{fence}{lang}\n{}\n{fence}", &text[..end])
    };
    let mut md = if media == "application/json" || media.ends_with("+json") {
        // Skip pretty-printing large payloads to prevent whitespace amplification.
        let pretty = if body.len() <= 64 * 1024 {
            serde_json::from_str::<Value>(body)
                .ok()
                .and_then(|v| serde_json::to_string_pretty(&v).ok())
                .filter(|s| s.len() <= max_bytes.min(body.len().saturating_mul(4).max(4096)))
                .unwrap_or_else(|| body.to_string())
        } else {
            body.to_string()
        };
        fenced("json", &pretty)
    } else if media == "text/csv" || media == "text/tab-separated-values" || media == "text/tsv" {
        let delim = if media == "text/csv" { ',' } else { '\t' };
        csv_to_markdown(body, delim, max_bytes)
    } else if media == "application/xml" || media == "text/xml" || media.ends_with("+xml") {
        fenced("xml", body)
    } else {
        body.to_string()
    };

    if md.len() > max_bytes {
        truncated = true;
        let mut end = max_bytes;
        while !md.is_char_boundary(end) {
            end -= 1;
        }
        md.truncate(end);
    }
    let fp = rc_native::xxh64(md.as_bytes(), 0);
    let sh = rc_native::simhash64(md.as_bytes());
    Document {
        url: url.to_string(),
        sha256: sha256_hex(body.as_bytes()),
        xxh64: format!("{fp:016x}"),
        simhash64: format!("{sh:016x}"),
        meta: Meta {
            content_type: Some(content_type.to_string()),
            ..Default::default()
        },
        content: md,
        truncated,
        parse_us: t0.elapsed().as_micros() as u64,
        ..Default::default()
    }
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

fn parse_csv_row(line: &str, delim: char) -> Vec<String> {
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(c);
            }
        } else if c == '"' && cur.is_empty() {
            in_quotes = true;
        } else if c == delim {
            cells.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    cells.push(cur);
    cells
}

const MAX_CSV_COLS: usize = 128;

fn csv_to_markdown(body: &str, delim: char, max_bytes: usize) -> String {
    let mut rows = body.lines().filter(|l| !l.trim().is_empty()).take(500);
    let Some(header_line) = rows.next() else {
        return String::new();
    };
    let headers: Vec<String> = parse_csv_row(header_line, delim)
        .into_iter()
        .take(MAX_CSV_COLS)
        .map(|s| s.trim().replace('|', "\\|"))
        .collect();
    if headers.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    out.push('|');
    for h in &headers {
        out.push_str(&format!(" {h} |"));
        if out.len() > max_bytes {
            return out;
        }
    }
    out.push('\n');
    out.push('|');
    for _ in &headers {
        out.push_str(" --- |");
    }
    out.push('\n');
    for line in rows {
        if out.len() > max_bytes {
            break;
        }
        let cells = parse_csv_row(line, delim);
        out.push('|');
        for i in 0..headers.len() {
            let v = cells
                .get(i)
                .map(|s| s.trim())
                .unwrap_or("")
                .replace('|', "\\|");
            out.push_str(&format!(" {v} |"));
            if out.len() > max_bytes {
                break;
            }
        }
        out.push('\n');
    }
    out
}

pub fn estimate_tokens(text: &str) -> usize {
    let mut ascii = 0usize;
    let mut non_ascii = 0usize;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii += 1;
        } else {
            non_ascii += 1;
        }
    }
    (ascii.div_ceil(4) + (non_ascii * 2).div_ceil(3)).max(usize::from(!text.trim().is_empty()))
}

pub fn chunk_markdown(markdown: &str, target_tokens: usize, overlap_tokens: usize) -> Vec<Chunk> {
    let target = target_tokens.max(32);
    let overlap = overlap_tokens.min(target / 2);

    // Intern heading paths by snapshot index to avoid cloning `Vec<String>` per block.
    let mut heading_stack: Vec<(usize, &str)> = Vec::new();
    let mut heading_paths: Vec<Vec<String>> = vec![Vec::new()];
    let mut cur_path_id = 0usize;

    struct Block<'a> {
        path_id: usize,
        kind: ChunkKind,
        text: &'a str,
        tokens: usize,
    }
    let mut blocks: Vec<Block<'_>> = Vec::new();

    let bytes = markdown.as_bytes();
    let mut pos = 0usize;
    let next_line = |p: &mut usize| -> Option<&str> {
        if *p >= bytes.len() {
            return None;
        }
        let start = *p;
        let rel = bytes[start..]
            .iter()
            .position(|&b| b == b'\n')
            .unwrap_or(bytes.len() - start);
        let end = start + rel;
        *p = (end + 1).min(bytes.len());
        let line = &markdown[start..end];
        Some(line.strip_suffix('\r').unwrap_or(line))
    };

    while pos < bytes.len() {
        let line_start = pos;
        let Some(line) = next_line(&mut pos) else {
            break;
        };
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let hashes = t.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes)
            && t.as_bytes()
                .get(hashes)
                .is_some_and(|b| b.is_ascii_whitespace())
        {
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
                text: line,
                tokens: estimate_tokens(line),
            });
            continue;
        }
        if t.starts_with("```") || t.starts_with("~~~") {
            let marker = t.as_bytes()[0];
            let width = t.bytes().take_while(|&b| b == marker).count();
            let mut end = pos;
            while let Some(next) = next_line(&mut pos) {
                end = pos;
                let close = next.trim();
                if close.len() >= width && close.bytes().all(|b| b == marker) {
                    break;
                }
            }
            let text = markdown[line_start..end].trim_end_matches(['\n', '\r']);
            blocks.push(Block {
                path_id: cur_path_id,
                kind: ChunkKind::Code,
                text,
                tokens: estimate_tokens(text),
            });
            continue;
        }
        let kind = if t.starts_with('|') {
            ChunkKind::Table
        } else if t.starts_with("- ") || t.starts_with("* ") {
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
            let nt = next.trim();
            if nt.is_empty() || nt.starts_with("```") || nt.starts_with('#') {
                pos = save;
                break;
            }
            end = pos;
        }
        let text = markdown[line_start..end].trim_end_matches(['\n', '\r']);
        blocks.push(Block {
            path_id: cur_path_id,
            kind,
            text,
            tokens: estimate_tokens(text),
        });
    }

    let mut chunks = Vec::new();
    let mut i = 0;
    while i < blocks.len() {
        let path_id = blocks[i].path_id;
        let mut j = i;
        let mut tokens = 0usize;
        let mut cap = 0usize;
        while j < blocks.len() {
            if j > i && blocks[j].path_id != path_id {
                break;
            }
            if j > i && tokens + blocks[j].tokens > target {
                break;
            }
            tokens += blocks[j].tokens;
            cap += blocks[j].text.len() + 2;
            j += 1;
        }
        let mut kind = blocks[i].kind;
        for b in &blocks[i + 1..j] {
            if b.kind != kind {
                kind = ChunkKind::Mixed;
                break;
            }
        }
        let mut text = String::with_capacity(cap);
        for (k, b) in blocks[i..j].iter().enumerate() {
            if k > 0 {
                text.push_str("\n\n");
            }
            text.push_str(b.text);
        }
        let id = format!("c_{:016x}", rc_native::xxh64(text.as_bytes(), i as u64));
        chunks.push(Chunk {
            id,
            index: chunks.len(),
            headings: heading_paths[path_id].clone(),
            kind,
            tokens_est: tokens,
            text,
        });
        if j >= blocks.len() {
            break;
        }
        let mut next = j;
        if overlap > 0 && blocks[j].path_id == path_id {
            let mut carried = 0;
            while next > i + 1 {
                let prev = next - 1;
                if carried + blocks[prev].tokens > overlap {
                    break;
                }
                carried += blocks[prev].tokens;
                next = prev;
            }
        }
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
        let md = csv_to_markdown(csv, ',', 1024 * 1024);
        assert!(md.contains("| alpha, beta | x\\|y |"), "{md}");
        assert!(md.contains("| gamma | he said \"hi\" |"), "{md}");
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
}
