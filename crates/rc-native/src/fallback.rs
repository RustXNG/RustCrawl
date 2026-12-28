//! Portable HTML parser used when the native kernels are unavailable.

use super::{ParsedHtml, StripOut, is_html_ws, scalar_entity, skip_comment};

const MAX_ATTRS: usize = 256;
const MAX_DEPTH: usize = 512;
const MAX_META: usize = 16 * 1024;
const MAX_LIST: usize = 512 * 1024;
const TOO_MANY_ATTRS: &str = "HTML tag exceeds maximum attribute limit (256)";

/// Returns the content end and the index past `</name ...>` of a raw-text element.
pub(crate) fn raw_close(src: &[u8], from: usize, name: &[u8]) -> (usize, usize) {
    let mut i = from;
    while i + 2 + name.len() < src.len() {
        let after = i + 2 + name.len();
        if src[i..].starts_with(b"</")
            && src[i + 2..after].eq_ignore_ascii_case(name)
            && (matches!(src[after], b'>' | b'/') || is_html_ws(src[after]))
        {
            let next = src[after..]
                .iter()
                .position(|&b| b == b'>')
                .map_or(src.len(), |gt| after + gt + 1);
            return (i, next);
        }
        i += 1;
    }
    (src.len(), src.len())
}

/// Scans attributes from `pos`, returning `(gt_index, self_close)`.
fn scan_attrs<'a>(
    src: &'a [u8],
    pos: usize,
    mut attr: impl FnMut(&'a [u8], &'a [u8]),
) -> (usize, bool) {
    let len = src.len();
    let mut i = pos;
    let skip_ws = |mut i: usize| {
        while i < len && is_html_ws(src[i]) {
            i += 1;
        }
        i
    };
    while i < len {
        i = skip_ws(i);
        if i >= len || src[i] == b'>' {
            return (i, false);
        }
        if src[i] == b'/' && (i + 1 >= len || src[i + 1] == b'>') {
            return ((i + 1).min(len), i + 1 < len && src[i + 1] == b'>');
        }
        let start = i;
        while i < len && !is_html_ws(src[i]) && !matches!(src[i], b'=' | b'>' | b'/') {
            i += 1;
        }
        if i == start {
            i += 1;
            continue;
        }
        let name = &src[start..i];
        i = skip_ws(i);
        let mut value: &[u8] = b"";
        if i < len && src[i] == b'=' {
            i = skip_ws(i + 1);
            if i < len && matches!(src[i], b'"' | b'\'') {
                let quote = src[i];
                i += 1;
                let end = src[i..]
                    .iter()
                    .position(|&b| b == quote)
                    .map_or(len, |n| i + n);
                value = &src[i..end];
                i = (end + 1).min(len);
            } else {
                let from = i;
                while i < len && !is_html_ws(src[i]) && src[i] != b'>' {
                    i += 1;
                }
                value = &src[from..i];
            }
        }
        attr(name, value);
    }
    (len, false)
}

fn name_end(src: &[u8], from: usize) -> usize {
    let mut i = from;
    while i < src.len() {
        let b = src[i];
        if !(b.is_ascii_alphanumeric() || b == b'_' || b == b':' || b == b'-') {
            break;
        }
        i += 1;
    }
    i
}

/// Returns the index past the close matching one already-open `<name>`.
pub(crate) fn skip_nested(src: &[u8], from: usize, name: &[u8]) -> usize {
    let len = src.len();
    let mut depth = 1usize;
    let mut i = from;
    while i < len {
        if src[i] != b'<' {
            i += 1;
            continue;
        }
        if src[i..].starts_with(b"<!--") {
            i = skip_comment(src, i);
            continue;
        }
        let is_close = src.get(i + 1) == Some(&b'/');
        let ns = i + 1 + usize::from(is_close);
        if !src.get(ns).is_some_and(u8::is_ascii_alphabetic) {
            i += 1;
            continue;
        }
        let ne = name_end(src, ns);
        let tag = &src[ns..ne];
        let same = tag.eq_ignore_ascii_case(name)
            && src
                .get(ne)
                .is_some_and(|&b| matches!(b, b'>' | b'/') || is_html_ws(b));
        let (gt, self_close) = scan_attrs(src, ne, |_, _| {});
        let mut after = (gt + 1).min(len);
        if same {
            if is_close {
                depth -= 1;
                if depth == 0 {
                    return after;
                }
            } else if !self_close {
                depth += 1;
            }
        } else if !is_close
            && !self_close
            // Markup-like strings in raw text must not change the depth.
            && [&b"script"[..], b"style", b"textarea"]
                .iter()
                .any(|raw| tag.eq_ignore_ascii_case(raw))
        {
            after = raw_close(src, after, tag).1;
        }
        i = after;
    }
    len
}

struct Attrs<'a>(Vec<(&'a [u8], &'a [u8])>);

impl<'a> Attrs<'a> {
    fn get(&self, name: &str) -> Option<&'a [u8]> {
        self.0
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name.as_bytes()))
            .map(|&(_, v)| v)
    }
}

fn contains_ci(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
}

fn decode(raw: &[u8]) -> String {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'&' {
            let (c, used) = scalar_entity(&raw[i..]);
            out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
            i += used;
        } else {
            out.push(raw[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Decodes a URL attribute, rejecting empty and `javascript:` values.
fn clean_url(raw: &[u8]) -> Option<String> {
    let mut url = String::new();
    for c in decode(raw).trim_matches(|c| c <= ' ').chars() {
        match c {
            ' ' => url.push_str("%20"),
            c if c.is_ascii_control() => {}
            c => url.push(c),
        }
    }
    let script = url
        .get(..11)
        .is_some_and(|s| s.eq_ignore_ascii_case("javascript:"));
    (!url.is_empty() && !script && url.len() <= 64 * 1024).then_some(url)
}

fn followable(url: &str) -> bool {
    !url.starts_with('#')
        && !["data:", "mailto:"].iter().any(|scheme| {
            url.get(..scheme.len())
                .is_some_and(|s| s.eq_ignore_ascii_case(scheme))
        })
}

/// Returns `(noindex, nofollow)`; `agent:` scopes the rest of its line.
pub(super) fn robots_flags(content: &str) -> (bool, bool) {
    let (mut noindex, mut nofollow) = (false, false);
    for line in content.split('\n') {
        let mut applies = true;
        for part in line.split(',') {
            let mut directive = part.trim();
            if let Some((agent, rest)) = directive.split_once(':') {
                let agent = agent.trim();
                let valued = [
                    "unavailable_after",
                    "max-snippet",
                    "max-image-preview",
                    "max-video-preview",
                ]
                .iter()
                .any(|k| agent.eq_ignore_ascii_case(k));
                if !valued {
                    applies = agent == "*" || agent.eq_ignore_ascii_case("rustcrawl");
                    directive = rest;
                }
            }
            for token in directive.split_ascii_whitespace().filter(|_| applies) {
                let none = token.eq_ignore_ascii_case("none");
                noindex |= none || token.eq_ignore_ascii_case("noindex");
                nofollow |= none || token.eq_ignore_ascii_case("nofollow");
            }
        }
    }
    (noindex, nofollow)
}

/// Appends `value` up to `cap` total bytes, flagging any cut.
fn push_capped(dst: &mut String, value: &str, cap: usize, truncated: &mut bool) {
    let mut end = value.len().min(cap.saturating_sub(dst.len()));
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    *truncated |= end < value.len();
    dst.push_str(&value[..end]);
}

fn set_once(dst: &mut String, raw: &[u8], cap: usize, truncated: &mut bool) {
    if dst.is_empty() {
        push_capped(dst, &decode(raw), cap, truncated);
    }
}

impl StripOut {
    fn text(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.put(b, false);
        }
    }

    /// Writes bytes unchanged after any pending separator.
    fn verbatim(&mut self, bytes: &[u8]) {
        let sep: &[u8] = match (self.buf.is_empty(), self.pending_nl, self.pending_space) {
            (true, ..) | (false, 0, false) => b"",
            (false, 0, true) => b" ",
            (false, 1, _) => b"\n",
            (false, ..) => b"\n\n",
        };
        self.pending_nl = 0;
        self.pending_space = false;
        self.push_raw(sep);
        self.push_raw(bytes);
    }

    fn push_raw(&mut self, bytes: &[u8]) {
        if self.truncated {
            return;
        }
        let room = self.cap.saturating_sub(self.buf.len());
        self.buf.extend_from_slice(&bytes[..bytes.len().min(room)]);
        self.truncated = bytes.len() > room;
    }
}

struct Open<'a> {
    name: &'a [u8],
    tag_id: u8,
    skip: bool,
}

impl Open<'_> {
    fn is(&self, names: &[&str]) -> bool {
        names
            .iter()
            .any(|n| self.name.eq_ignore_ascii_case(n.as_bytes()))
    }
}

struct OpenCounts([u32; 128]);

impl Default for OpenCounts {
    fn default() -> Self {
        Self([0; 128])
    }
}

fn tag_id_bytes(name: &[u8]) -> u8 {
    let mut buf = [0u8; 16];
    if name.len() > buf.len() {
        return 0;
    }
    for (dst, &b) in buf.iter_mut().zip(name.iter()) {
        *dst = b.to_ascii_lowercase();
    }
    let s = std::str::from_utf8(&buf[..name.len()]).unwrap_or("");
    crate::dom::table::tag_id(s)
}

struct Anchor {
    text: StripOut,
    href: Option<String>,
}

#[derive(Default)]
struct Parser<'a> {
    doc: ParsedHtml,
    plain: bool,
    out: StripOut,
    stack: Vec<Open<'a>>,
    open_counts: OpenCounts,
    open_custom: u32,
    anchor: Option<Anchor>,
    pre: Option<Vec<u8>>,
    title: Option<StripOut>,
    seen_title: bool,
    /// List or heading marker owed to the next visible content.
    marker: Option<String>,
    skipped: usize,
    /// A skipped element that did not fit on the stack, with its nesting depth.
    overflow: Option<(&'a [u8], usize)>,
    link_bytes: usize,
    head_link_bytes: usize,
}

impl<'a> Parser<'a> {
    fn hidden(&self) -> bool {
        self.skipped > 0 || self.overflow.is_some()
    }

    /// Whether Markdown markers may be written here.
    fn marking(&self) -> bool {
        !self.plain && !self.hidden() && self.anchor.is_none()
    }

    fn inside(&self, names: &[&str]) -> bool {
        self.stack.iter().any(|o| o.is(names))
    }

    fn quote_prefix(&self) -> String {
        let depth = self.stack.iter().filter(|o| o.is(&["blockquote"])).count();
        if self.plain {
            String::new()
        } else {
            "> ".repeat(depth)
        }
    }

    fn block(&mut self, newlines: u8) {
        if self.hidden() {
            return;
        }
        if let Some(anchor) = &mut self.anchor {
            anchor.text.pending_space = true;
        } else if self.marker.is_none() {
            self.out.pending_nl = self.out.pending_nl.max(newlines);
        }
    }

    /// Writes the line prefix owed ahead of visible body content.
    fn begin(&mut self) {
        if self.out.buf.is_empty() || self.out.pending_nl > 0 {
            let quote = self.quote_prefix();
            self.out.text(quote.as_bytes());
        }
        if let Some(marker) = self.marker.take() {
            self.out.verbatim(marker.as_bytes());
            // Plain text uses an empty marker that only keeps list items tight.
            self.out.pending_space = !marker.is_empty();
        }
    }

    fn emit(&mut self, bytes: &[u8]) {
        let blank = bytes.iter().all(|&b| is_html_ws(b));
        if let Some(title) = &mut self.title {
            title.text(bytes);
        } else if self.hidden() {
        } else if let Some(pre) = &mut self.pre {
            let room = self.out.cap.saturating_sub(pre.len());
            if bytes.len() > room {
                self.doc.truncated = true;
                let take = match std::str::from_utf8(&bytes[..room]) {
                    Ok(_) => room,
                    Err(e) => e.valid_up_to(),
                };
                pre.extend_from_slice(&bytes[..take]);
            } else {
                pre.extend_from_slice(bytes);
            }
        } else if let Some(anchor) = &mut self.anchor {
            for &b in bytes {
                if !self.plain && matches!(b, b'[' | b']' | b'\\') {
                    anchor.text.put(b'\\', false);
                }
                anchor.text.put(b, false);
            }
        } else {
            if !blank {
                self.begin();
            }
            self.out.text(bytes);
        }
    }

    fn flush_anchor(&mut self) {
        let Some(Anchor { text, href }) = self.anchor.take() else {
            return;
        };
        let trail = text.pending_space;
        let (text, cut) = text.finish();
        self.doc.truncated |= cut;
        if self.hidden() {
            return;
        }
        let href = href.filter(|_| !self.plain);
        let body = match (text.is_empty(), href) {
            (false, Some(href)) => format!("[{text}]({href})"),
            (false, None) => text,
            (true, Some(href)) => href,
            (true, None) => {
                self.out.pending_space |= trail;
                return;
            }
        };
        self.begin();
        self.out.verbatim(body.as_bytes());
        self.out.pending_space = trail;
    }

    fn flush_pre(&mut self) {
        let Some(pre) = self.pre.take() else { return };
        let start = pre.iter().position(|&b| b != b'\n').unwrap_or(pre.len());
        let end = pre
            .iter()
            .rposition(|&b| !matches!(b, b'\n' | b'\r'))
            .map_or(start, |i| i + 1);
        if start >= end || self.hidden() {
            return;
        }
        self.block(2);
        self.begin();
        let body = &pre[start..end];
        if self.plain {
            self.out.verbatim(body);
        } else {
            let quote = self.quote_prefix();
            self.out.verbatim(b"```\n");
            for line in body.split(|&b| b == b'\n') {
                self.out.push_raw(quote.as_bytes());
                self.out.push_raw(line);
                self.out.push_raw(b"\n");
            }
            self.out.push_raw(quote.as_bytes());
            self.out.push_raw(b"```");
        }
        self.block(2);
    }

    fn finish_title(&mut self) {
        let Some(title) = self.title.take() else {
            return;
        };
        let (title, cut) = title.finish();
        self.doc.truncated |= cut;
        if title.is_empty() {
            return;
        }
        // The first <title> replaces a meta-supplied one.
        if !self.seen_title {
            self.doc.title.clear();
        }
        self.seen_title = true;
        let cut = &mut self.doc.truncated;
        push_capped(&mut self.doc.title, &title, MAX_META, cut);
    }

    /// Pops frames down to and including index `k`.
    fn pop_to(&mut self, k: usize) {
        while self.stack.len() > k {
            let Some(top) = self.stack.last() else { break };
            let name = top.name.to_ascii_lowercase();
            let skip = top.skip;
            match name.as_slice() {
                b"a" => self.flush_anchor(),
                b"pre" => self.flush_pre(),
                b"title" => self.finish_title(),
                _ => {}
            }
            // Popped after the flush so it still sees its enclosing quotes.
            if let Some(frame) = self.stack.pop() {
                if frame.tag_id > 0 {
                    self.open_counts.0[frame.tag_id as usize] -= 1;
                } else {
                    self.open_custom -= 1;
                }
            }
            if skip {
                self.skipped -= 1;
                continue;
            }
            match name.as_slice() {
                b"p" | b"div" | b"section" | b"article" | b"main" | b"blockquote" | b"table"
                | b"ul" | b"ol" | b"figure" | b"figcaption" | b"details" | b"summary" => {
                    self.block(2);
                }
                b"h1" | b"h2" | b"h3" | b"h4" | b"h5" | b"h6" => {
                    self.marker = None;
                    self.block(2);
                }
                b"li" => {
                    self.marker = None;
                    self.block(1);
                    self.out.pending_nl = self.out.pending_nl.min(1);
                }
                b"tr" | b"dt" | b"dd" => self.block(1),
                b"td" | b"th" => self.out.pending_space = true,
                _ => {}
            }
        }
    }

    /// Closes the nearest `want` element unless a `barrier` is reached first.
    fn implicit_close(&mut self, want: &[&str], barrier: &[&str]) {
        for k in (0..self.stack.len()).rev() {
            if self.stack[k].is(want) {
                self.pop_to(k);
                return;
            }
            if self.stack[k].is(barrier) {
                return;
            }
        }
    }

    fn implicit_end_tags(&mut self, tag: &str) {
        use crate::dom::table::*;
        match tag {
            "li" => {
                if self.open_counts.0[TAG_P as usize] != 0 {
                    self.implicit_close(&["p"], &["table", "li", "blockquote"]);
                }
                if self.open_counts.0[TAG_LI as usize] != 0 {
                    self.implicit_close(&["li"], &["ul", "ol", "table"]);
                }
            }
            "dt" | "dd" => {
                if (self.open_counts.0[TAG_DT as usize] | self.open_counts.0[TAG_DD as usize]) != 0
                {
                    self.implicit_close(&["dt", "dd"], &["dl", "table"]);
                }
            }
            "td" | "th" => {
                if (self.open_counts.0[TAG_TD as usize] | self.open_counts.0[TAG_TH as usize]) != 0
                {
                    self.implicit_close(&["td", "th"], &["tr", "table"]);
                }
            }
            "tr" => {
                if self.open_counts.0[TAG_TR as usize] != 0 {
                    self.implicit_close(&["tr"], &["table"]);
                }
            }
            "p" | "div" | "section" | "ul" | "ol" | "dl" | "pre" | "table" | "blockquote"
            | "main" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
                if self.open_counts.0[TAG_P as usize] != 0 =>
            {
                self.implicit_close(
                    &["p"],
                    &["table", "td", "th", "tr", "a", "blockquote", "li"],
                );
            }
            _ => {}
        }
    }

    fn close(&mut self, name: &[u8]) {
        if let Some((tag, depth)) = &mut self.overflow {
            if tag.eq_ignore_ascii_case(name) {
                *depth -= 1;
                if *depth == 0 {
                    self.overflow = None;
                }
            }
            return;
        }
        let id = tag_id_bytes(name);
        if if id > 0 {
            self.open_counts.0[id as usize] == 0
        } else {
            self.open_custom == 0
        } {
            return;
        }
        if let Some(k) = self
            .stack
            .iter()
            .rposition(|o| o.tag_id == id && (id > 0 || o.name.eq_ignore_ascii_case(name)))
        {
            self.pop_to(k);
        }
    }

    fn push_open(&mut self, name: &'a [u8], tag_id: u8, skip: bool) {
        if tag_id > 0 {
            self.open_counts.0[tag_id as usize] += 1;
        } else {
            self.open_custom += 1;
        }
        self.stack.push(Open { name, tag_id, skip });
    }

    fn meta(&mut self, attrs: &Attrs<'a>) {
        let doc = &mut self.doc;
        let cut = &mut doc.truncated;
        let Some(content) = attrs.get("content") else {
            return;
        };
        if attrs
            .get("http-equiv")
            .is_some_and(|v| v.eq_ignore_ascii_case(b"refresh"))
        {
            if let Some(i) = content
                .windows(4)
                .position(|w| w.eq_ignore_ascii_case(b"url="))
            {
                let quoted = |b: &u8| is_html_ws(*b) || matches!(b, b'"' | b'\'');
                let mut url = &content[i + 4..];
                while url.first().is_some_and(quoted) {
                    url = &url[1..];
                }
                while url.last().is_some_and(quoted) {
                    url = &url[..url.len() - 1];
                }
                set_once(&mut doc.meta_refresh, url, MAX_META, cut);
            }
            return;
        }
        let Some(key) = attrs.get("name").or_else(|| attrs.get("property")) else {
            return;
        };
        if content.is_empty() {
            return;
        }
        let (dst, cap) = match key.to_ascii_lowercase().as_slice() {
            b"description" | b"og:description" | b"twitter:description" => {
                (&mut doc.description, MAX_META)
            }
            b"og:title" | b"twitter:title" => (&mut doc.title, MAX_META),
            b"author" | b"article:author" | b"dc.creator" => (&mut doc.author, MAX_META),
            b"article:published_time" | b"publish-date" | b"date" => (&mut doc.published, 256),
            b"article:modified_time" | b"last-modified" => (&mut doc.modified, 256),
            b"og:image" | b"twitter:image" => (&mut doc.image, MAX_META),
            b"og:site_name" => (&mut doc.site_name, MAX_META),
            b"og:type" => (&mut doc.og_type, 256),
            b"og:url" => (&mut doc.og_url, MAX_META),
            b"article:section" => (&mut doc.section, MAX_META),
            b"robots" | b"rustcrawl" => {
                let (noindex, nofollow) = robots_flags(&String::from_utf8_lossy(content));
                doc.noindex |= noindex;
                doc.nofollow |= nofollow;
                (&mut doc.robots, 256)
            }
            _ => return,
        };
        set_once(dst, content, cap, cut);
    }

    fn link_tag(&mut self, attrs: &Attrs<'a>) {
        let (Some(rel), Some(href)) = (attrs.get("rel"), attrs.get("href")) else {
            return;
        };
        let Some(url) = clean_url(href) else { return };
        if contains_ci(rel, "canonical") {
            if self.doc.canonical.is_empty() {
                let cut = &mut self.doc.truncated;
                push_capped(&mut self.doc.canonical, &url, MAX_META, cut);
            }
            return;
        }
        if !contains_ci(rel, "alternate") {
            return;
        }
        if url.len() >= MAX_META.saturating_sub(self.head_link_bytes) {
            self.doc.truncated = true;
            return;
        }
        if let Some(lang) = attrs.get("hreflang").filter(|v| !v.is_empty()) {
            let lang: Vec<u8> = lang
                .iter()
                .copied()
                .filter(|&b| b > 0x20 && b != 0x7f)
                .take(62)
                .collect();
            self.head_link_bytes += url.len() + 1;
            let lang = String::from_utf8_lossy(&lang).into_owned();
            self.doc.alternates.push((lang, url.clone()));
        }
        if attrs.get("type").is_some_and(|ty| {
            ["rss", "atom", "feed+json"]
                .iter()
                .any(|k| contains_ci(ty, k))
        }) {
            self.head_link_bytes += url.len() + 1;
            self.doc.feeds.push(url);
        }
    }

    /// Records an anchor's link, returning its URL when followable.
    fn record_link(&mut self, attrs: &Attrs<'a>) -> Option<String> {
        let url = clean_url(attrs.get("href")?).filter(|u| followable(u))?;
        if self.link_bytes + url.len() + 3 > MAX_LIST {
            self.doc.truncated = true;
        } else {
            self.link_bytes += url.len() + 3;
            let nofollow = attrs
                .get("rel")
                .is_some_and(|r| contains_ci(r, "nofollow") || contains_ci(r, "ugc"));
            self.doc.links.push((nofollow, url.clone()));
        }
        Some(url)
    }

    fn open(&mut self, name: &'a [u8], attrs: &Attrs<'a>, self_close: bool, only_main: bool) {
        let mut lower_buf = [0u8; 16];
        let owned_lower;
        let tag: &str = if name.len() <= lower_buf.len() {
            for (dst, &b) in lower_buf.iter_mut().zip(name.iter()) {
                *dst = b.to_ascii_lowercase();
            }
            std::str::from_utf8(&lower_buf[..name.len()]).unwrap()
        } else {
            owned_lower = String::from_utf8_lossy(&name.to_ascii_lowercase()).into_owned();
            owned_lower.as_str()
        };
        let id = crate::dom::table::tag_id(tag);
        if let Some((outer, depth)) = &mut self.overflow {
            if outer.eq_ignore_ascii_case(name) {
                *depth += 1;
            } else if tag == "a" {
                self.doc.anchor_count += 1;
                self.record_link(attrs);
            }
            return;
        }
        match tag {
            "html" => {
                if let Some(lang) = attrs.get("lang") {
                    let cut = &mut self.doc.truncated;
                    set_once(&mut self.doc.language, lang, 128, cut);
                }
                return;
            }
            "base" => {
                if self.doc.base_href.is_empty()
                    && let Some(url) = attrs.get("href").and_then(clean_url)
                {
                    let cut = &mut self.doc.truncated;
                    push_capped(&mut self.doc.base_href, &url, MAX_META, cut);
                }
                return;
            }
            "meta" => return self.meta(attrs),
            "link" => return self.link_tag(attrs),
            "br" => {
                if let Some(pre) = &mut self.pre {
                    pre.push(b'\n');
                } else if !self.hidden() {
                    match &mut self.anchor {
                        Some(anchor) => anchor.text.pending_space = true,
                        None => self.out.pending_nl = (self.out.pending_nl + 1).min(2),
                    }
                }
                return;
            }
            "hr" => {
                self.implicit_close(&["p"], &["table", "td", "th", "a"]);
                self.block(2);
                if self.marking() {
                    self.begin();
                    self.out.text(b"---");
                    self.block(2);
                }
                return;
            }
            "img" | "input" | "area" | "col" | "wbr" | "embed" | "param" | "track" | "source" => {
                return;
            }
            _ => {}
        }
        if tag == "div"
            && attrs.get("id").is_some_and(|id| {
                ["__next", "__nuxt", "root", "app"]
                    .iter()
                    .any(|k| id.eq_ignore_ascii_case(k.as_bytes()))
            })
        {
            self.doc.has_spa_root = true;
        }
        self.implicit_end_tags(tag);

        let skip = only_main
            && (matches!(tag, "nav" | "footer" | "aside")
                || (tag == "header" && !self.inside(&["main", "article"]))
                || attrs.get("hidden").is_some()
                || attrs
                    .get("aria-hidden")
                    .is_some_and(|v| v.eq_ignore_ascii_case(b"true")));
        if tag == "a" {
            self.doc.anchor_count += 1;
            let href = self.record_link(attrs);
            if !skip
                && self.stack.len() < MAX_DEPTH
                && !self.hidden()
                && self.anchor.is_none()
                && self.pre.is_none()
                && !self_close
            {
                let text = StripOut {
                    cap: self.out.cap,
                    ..Default::default()
                };
                self.anchor = Some(Anchor { text, href });
            }
        }
        if self_close {
            return;
        }
        if self.stack.len() >= MAX_DEPTH {
            if skip {
                self.overflow = Some((name, 1));
            } else if matches!(tag, "p" | "div" | "section" | "li" | "tr") {
                self.block(2);
            }
            return;
        }
        if skip {
            self.skipped += 1;
            self.push_open(name, id, skip);
            return;
        }
        match tag {
            "main" | "article" => {
                self.doc.has_main_tag = true;
                self.block(2);
            }
            "title" if self.title.is_none() => {
                self.title = Some(StripOut {
                    cap: MAX_META,
                    ..Default::default()
                });
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.block(2);
                if self.marking() {
                    self.marker = Some("#".repeat(usize::from(name[1] - b'0')));
                }
            }
            "li" => {
                self.marker = None;
                self.block(1);
                if self.plain && !self.hidden() && self.anchor.is_none() {
                    self.marker = Some(String::new());
                } else if self.marking() {
                    let lists = self.stack.iter().filter(|o| o.is(&["ul", "ol"])).count();
                    let indent = "  ".repeat(lists.saturating_sub(1));
                    self.marker = Some(format!("{indent}-"));
                }
            }
            "pre" => {
                self.block(2);
                if self.pre.is_none() && self.anchor.is_none() {
                    self.pre = Some(Vec::new());
                }
            }
            "tr" | "dt" | "dd" => self.block(1),
            "td" | "th" => self.out.pending_space = true,
            "p" | "div" | "section" | "blockquote" | "table" | "ul" | "ol" | "figure"
            | "figcaption" | "details" | "summary" => self.block(2),
            _ => {}
        }
        self.push_open(name, id, skip);
    }
}

/// Parses HTML without native kernels into basic Markdown or plain text.
pub(crate) fn scalar_parse_html(
    html: &str,
    only_main: bool,
    max_bytes: usize,
    plain_text: bool,
) -> Result<ParsedHtml, &'static str> {
    let src = html.as_bytes();
    let len = src.len();
    let cap = if max_bytes == 0 {
        4 * 1024 * 1024
    } else {
        max_bytes
    };
    let mut p = Parser {
        plain: plain_text,
        out: StripOut {
            cap,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut json_bytes = 0;
    let mut i = 0;
    while i < len {
        let run = src[i..]
            .iter()
            .position(|&b| matches!(b, b'<' | b'&' | 0))
            .unwrap_or(len - i);
        if run > 0 {
            p.doc.text_bytes += run as u64;
            if p.anchor.is_some() {
                p.doc.link_text_bytes += run as u64;
            }
            p.emit(&src[i..i + run]);
            i += run;
            continue;
        }
        match src[i] {
            0 => {
                i += 1;
                continue;
            }
            b'&' => {
                let (c, used) = scalar_entity(&src[i..]);
                p.emit(c.encode_utf8(&mut [0; 4]).as_bytes());
                i += used;
                continue;
            }
            _ => {}
        }
        if src[i..].starts_with(b"<!--") {
            i = skip_comment(src, i);
            continue;
        }
        let is_close = src.get(i + 1) == Some(&b'/');
        let ns = i + 1 + usize::from(is_close);
        if matches!(src.get(ns), Some(b'!' | b'?')) {
            i = src[i..]
                .iter()
                .position(|&b| b == b'>')
                .map_or(len, |n| i + n + 1);
            continue;
        }
        let ne = name_end(src, ns);
        if ne == ns {
            p.emit(b"<");
            i += 1;
            continue;
        }
        p.doc.tag_count += 1;
        let name = &src[ns..ne];
        if is_close && src.get(ne) == Some(&b'>') {
            i = ne + 1;
            p.close(name);
            continue;
        }
        let mut attrs = Attrs(Vec::new());
        let mut count = 0usize;
        let (gt, self_close) = if src.get(ne) == Some(&b'>') {
            (ne, false)
        } else {
            scan_attrs(src, ne, |n, v| {
                count += 1;
                if count <= MAX_ATTRS {
                    attrs.0.push((n, v));
                }
            })
        };
        if count > MAX_ATTRS {
            return Err(TOO_MANY_ATTRS);
        }
        p.doc.max_tag_attrs = p.doc.max_tag_attrs.max(count as u64);
        let after = (gt + 1).min(len);
        i = after;
        if is_close {
            p.close(name);
            continue;
        }
        let is = |tag: &str| name.eq_ignore_ascii_case(tag.as_bytes());
        if is("script") {
            p.doc.script_count += 1;
            if !self_close {
                let (end, next) = raw_close(src, after, name);
                p.doc.script_bytes += (end - after) as u64;
                if attrs.get("type").is_some_and(|t| contains_ci(t, "ld+json")) {
                    p.doc.has_json_ld = true;
                    let body = String::from_utf8_lossy(&src[after..end]);
                    let mut json = String::new();
                    let room = MAX_LIST - json_bytes;
                    push_capped(&mut json, body.trim(), room, &mut p.doc.truncated);
                    json_bytes += json.len();
                    if !json.is_empty() {
                        p.doc.json_ld.push(json);
                    }
                }
                i = next;
            }
        } else if is("template") || is("svg") {
            if !self_close {
                i = skip_nested(src, after, name);
            }
        } else if ["style", "noscript", "iframe", "canvas", "textarea"]
            .into_iter()
            .any(is)
        {
            if !self_close {
                i = raw_close(src, after, name).1;
            }
        } else {
            p.open(name, &attrs, self_close, only_main);
        }
    }
    p.pop_to(0);
    p.flush_anchor();
    let (text, cut) = p.out.finish();
    let mut doc = p.doc;
    doc.markdown = text;
    doc.markdown.truncate(doc.markdown.trim_end().len());
    doc.truncated |= cut;
    Ok(doc)
}

pub(super) fn scan_marks(bytes: &[u8]) -> u32 {
    let mut marks = 0;
    let mut dollar = false;
    for &b in bytes {
        marks |= u32::from(b >= 128)
            | (u32::from(b == 0) << 1)
            | (u32::from(b == 13) << 2)
            | (u32::from(dollar && b == b'R') << 3)
            | (u32::from(b == 27) << 4);
        dollar = b == b'$';
    }
    marks
}

#[inline]
pub(super) fn visible_metrics(bytes: &[u8]) -> (usize, usize, usize) {
    let (mut weight, mut chars) = (0, 0);
    let (mut words, mut wide, mut prev) = (0, 0, false);
    for (i, &b) in bytes.iter().enumerate() {
        weight += usize::from(b > 32) + usize::from(b >= 192) + usize::from(b >= 227);
        chars += usize::from((33..128).contains(&b) || b >= 192);
        if b == 227 && bytes[i..].starts_with(b"\xe3\x80\x80") {
            weight -= 2;
        }
        let letter = b.is_ascii_alphanumeric() || b >= 128;
        words += usize::from(letter && !prev && b < 227);
        wide += usize::from(b >= 227);
        prev = letter;
    }
    (weight, chars, words + wide / 2)
}

pub(super) fn weigh_utf8(bytes: &[u8]) -> (usize, usize) {
    let (weight, chars, _) = visible_metrics(bytes);
    (weight, chars)
}

pub(super) fn word_count(bytes: &[u8]) -> usize {
    visible_metrics(bytes).2
}

#[inline]
pub(super) fn find_json_escape(buf: &[u8]) -> usize {
    buf.iter()
        .position(|&b| b < 0x20 || b == b'"' || b == b'\\')
        .unwrap_or(buf.len())
}

#[path = "portable_dom.rs"]
pub(super) mod dom;
