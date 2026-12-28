use super::{
    CP1252_C1, DistillDefect, DistillOpts, DistilledHtml, PageType, ParsedHtml, fallback,
    weigh_utf8_with, word_count_with,
};

use std::collections::HashMap;
use std::ops::Range;

#[path = "metadata.rs"]
mod metadata;
#[path = "render.rs"]
mod render;
#[path = "selector.rs"]
mod selector;

pub(super) mod table {
    include!(concat!(env!("OUT_DIR"), "/tables.rs"));
}
use table::*;

pub(super) type Result<T> = std::result::Result<T, &'static str>;
const LARGE: &str = "HTML exceeds the arena offset range";

// Decoded spans start at html.len(), keeping the original allocation borrowed.
#[derive(Clone, Copy)]
pub(crate) struct Source<'a> {
    html: &'a str,
    decoded: &'a str,
}
impl<'a> From<&'a str> for Source<'a> {
    fn from(html: &'a str) -> Self {
        Self { html, decoded: "" }
    }
}
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub(super) struct Span {
    pub off: u32,
    pub len: u32,
}
impl Span {
    pub fn new(start: usize, end: usize) -> Self {
        Self {
            off: start as u32,
            len: (end - start) as u32,
        }
    }
    pub fn get(self, s: Source<'_>) -> &str {
        let off = self.off as usize;
        let (buf, start) = if off < s.html.len() {
            (s.html, off)
        } else {
            (s.decoded, off - s.html.len())
        };
        &buf[start..start + self.len as usize]
    }
    // Byte view for ASCII scans; skips the str boundary checks of `get`.
    pub fn bytes<'a>(self, s: Source<'a>) -> &'a [u8] {
        let off = self.off as usize;
        let (buf, start) = if off < s.html.len() {
            (s.html.as_bytes(), off)
        } else {
            (s.decoded.as_bytes(), off - s.html.len())
        };
        &buf[start..start + self.len as usize]
    }
}
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub(super) struct Attr {
    pub key: Span,
    pub value: Span,
}
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub(super) struct Node {
    pub bits: u64,
    pub data: Span,
    pub first: u32,
    pub count: u32,
    pub parent: u32,
    pub end: u32,
    pub prev: u32,
    // Closing offset or script length until selector evaluation reuses this field.
    pub rank: u32,
    pub kind: u8,
    pub drop: u8,
    pub selected: u8,
    pub last: u8,
    pub traits: u32,
    pub tag_id: u8,
}
impl Node {
    pub fn attrs(self, attrs: &[Attr]) -> &[Attr] {
        &attrs[self.first as usize..(self.first + self.count) as usize]
    }
    pub fn attr<'a>(self, s: Source<'a>, attrs: &[Attr], key: &str) -> Option<&'a str> {
        self.attrs(attrs)
            .iter()
            .find(|a| a.key.bytes(s).eq_ignore_ascii_case(key.as_bytes()))
            .map(|a| a.value.get(s))
    }
    pub fn tag(self, s: Source<'_>) -> &str {
        if self.kind == 0 { self.data.get(s) } else { "" }
    }
    pub fn range(self, index: usize) -> Range<usize> {
        index..self.end as usize
    }
}
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub(super) struct Fact {
    pub flags: u32,
    pub weight: u32,
}
#[derive(Default)]
#[repr(C)]
pub(super) struct Signals {
    pub own: u64,
    pub linked: u64,
    pub paragraphs: u64,
    pub prices: u64,
    pub products: u64,
    pub carts: u64,
    pub forum: u64,
    pub posts: u64,
    pub manual: u64,
    pub code: u64,
    pub articles: u64,
    pub path: i32,
    pub hints: u32,
}
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub(super) struct Test {
    pub key: Span,
    pub value: Span,
    pub a: i32,
    pub b: i32,
    pub op: u8,
    pub join: u8,
    pub neg: u8,
}

#[cfg(rc_has_native_kernels)]
mod native {
    use super::*;
    #[repr(C)]
    pub struct Arena {
        pub nodes: *mut Node,
        pub attrs: *mut Attr,
        pub len: usize,
        cap: usize,
        pub nattrs: usize,
        acap: usize,
    }
    impl Drop for Arena {
        fn drop(&mut self) {
            // SAFETY: The arena owns both C allocations until this guard drops.
            unsafe { rc_dom_free(self) }
        }
    }
    unsafe extern "C" {
        pub fn rc_dom_parse(src: *const u8, len: usize, out: *mut Arena) -> i32;
        fn rc_dom_free(arena: *mut Arena);
        pub fn rc_dom_distill(
            src: *const u8,
            decoded: *const u8,
            split: usize,
            attrs: *const Attr,
            nodes: *mut Node,
            len: usize,
            facts: *const Fact,
            signals: *const Signals,
            all: i32,
            root: *mut u32,
            whole: *mut u8,
        ) -> i32;
        pub fn rc_dom_select(
            src: *const u8,
            decoded: *const u8,
            split: usize,
            nodes: *mut Node,
            len: usize,
            attrs: *const Attr,
            selector: *const u8,
            tests: *const Test,
            count: usize,
        ) -> i32;
    }
}

fn with_arena<T>(html: &str, run: impl FnOnce(&mut [Node], &mut [Attr]) -> Result<T>) -> Result<T> {
    if html.len() >= u32::MAX as usize {
        return Err(LARGE);
    }
    #[cfg(rc_has_native_kernels)]
    if super::native_active() {
        let mut out = std::mem::MaybeUninit::uninit();
        // SAFETY: Successful parsing initializes the arena and disjoint buffers. The guard
        // owns them throughout the closure. The root is always present.
        unsafe {
            if native::rc_dom_parse(html.as_ptr(), html.len(), out.as_mut_ptr()) != 0 {
                return Err("DOM allocation failed");
            }
            let guard = out.assume_init();
            let n = std::slice::from_raw_parts_mut(guard.nodes, guard.len);
            let a = if guard.nattrs == 0 {
                &mut []
            } else {
                std::slice::from_raw_parts_mut(guard.attrs, guard.nattrs)
            };
            return run(n, a);
        }
    }
    let (mut nodes, mut attrs) = fallback::dom::parse(html);
    run(&mut nodes, &mut attrs)
}

fn entity(s: &str, attribute: bool, out: &mut String) -> usize {
    if let Some(raw) = s.strip_prefix('#') {
        let hex = raw.starts_with(['x', 'X']);
        let digits = &raw[usize::from(hex)..];
        let len = digits
            .bytes()
            .take_while(|b| {
                if hex {
                    b.is_ascii_hexdigit()
                } else {
                    b.is_ascii_digit()
                }
            })
            .count();
        if len == 0 {
            return 0;
        }
        let cp = u32::from_str_radix(&digits[..len], if hex { 16 } else { 10 }).unwrap_or(0xfffd);
        let cp = match cp {
            0 => 0xfffd,
            128..=159 => CP1252_C1[cp as usize - 128] as u32,
            _ => cp,
        };
        out.push(char::from_u32(cp).unwrap_or('\u{fffd}'));
        return 1 + usize::from(hex) + len + usize::from(digits[len..].starts_with(';'));
    }
    for (name, ch) in [
        ("amp;", '&'),
        ("nbsp;", '\u{a0}'),
        ("quot;", '"'),
        ("lt;", '<'),
        ("gt;", '>'),
        ("mdash;", '—'),
        ("ndash;", '–'),
    ] {
        if s.starts_with(name) {
            out.push(ch);
            return name.len();
        }
    }
    let len = s
        .bytes()
        .take(32)
        .take_while(u8::is_ascii_alphanumeric)
        .count();
    if attribute
        && s.as_bytes()
            .get(len)
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'=')
    {
        return 0;
    }
    let end = len + usize::from(s[len..].starts_with(';'));
    // An alphanumeric suffix prevents partial entity matches in attributes.
    let shortest = if attribute { len.max(1) } else { 1 };
    for i in (shortest..=end).rev() {
        if let Ok(pos) = ENTITIES.binary_search_by_key(&&s[..i], |&(key, _)| key) {
            if attribute
                && !s[..i].ends_with(';')
                && s.as_bytes()
                    .get(i)
                    .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'=')
            {
                break;
            }
            out.push_str(ENTITIES[pos].1);
            return i;
        }
    }
    0
}
fn normalize(src: &str, buf: &mut String, span: &mut Span, attr: bool) -> Result<()> {
    let mut raw = span.get(src.into());
    let mut b = raw.as_bytes();
    // Long runs without NUL only ever need `&`; short or NUL-bearing runs also stop at NUL.
    let amp_only = b.len() >= 16 && super::find_byte(b, 0) == b.len();
    // Native scans use the SIMD find; portable keeps the old memchr-backed find.
    let native = super::native_active();
    let find = |raw: &str, b: &[u8]| -> usize {
        if native {
            let amp = super::find_byte(b, b'&');
            if amp_only {
                return amp;
            }
            amp.min(super::find_byte(b, 0))
        } else if amp_only {
            raw.find('&').unwrap_or(raw.len())
        } else {
            b.iter()
                .position(|&x| x == b'&' || x == 0)
                .unwrap_or(b.len())
        }
    };
    let mut i = find(raw, b);
    if i == b.len() {
        return Ok(());
    }
    let out = buf;
    // The span copy plus one entity expansion fit without regrowing.
    out.reserve(b.len() + 32);
    let start = out.len();
    loop {
        out.push_str(&raw[..i]);
        let byte = b[i];
        raw = &raw[i + 1..];
        b = raw.as_bytes();
        if byte == 0 {
            out.push('\u{fffd}');
        } else {
            let used = entity(raw, attr, out);
            if used == 0 {
                out.push('&')
            }
            raw = &raw[used..];
            b = raw.as_bytes();
        }
        i = find(raw, b);
        if i == b.len() {
            break;
        }
    }
    out.push_str(raw);
    if out.len() >= u32::MAX as usize - src.len() {
        return Err(LARGE);
    }
    *span = Span::new(src.len() + start, src.len() + out.len());
    Ok(())
}

fn has_stream_markers(html: &str) -> bool {
    let mut rest = html;
    while let Some(pos) = rest.find("$R") {
        let after = &rest[pos + 2..];
        if after.starts_with("S(\"") || after.starts_with("C(\"") {
            return true;
        }
        rest = after;
    }
    false
}

fn streamed(s: Source<'_>, html: &str, n: &[Node], attrs: &[Attr]) -> Option<Vec<Node>> {
    let mut ids = HashMap::new();
    for (i, node) in n.iter().enumerate() {
        if matches!(node.tag_id, TAG_TEMPLATE | TAG_DIV)
            && let Some(id) = node.attr(s, attrs, "id")
        {
            ids.entry(id).or_insert(i);
        }
    }
    // Each closing marker belongs to the nearest unmatched boundary among siblings.
    let mut ends = HashMap::<u32, Vec<usize>>::new();
    let mut boundaries = HashMap::new();
    for (i, node) in n.iter().enumerate().rev() {
        if node.kind == 3 {
            if node.data.get(s) == "/$" {
                ends.entry(node.parent).or_default().push(i + 1);
            } else if let Some(stack) = ends.get_mut(&node.parent) {
                stack.pop();
            }
        } else if node.tag_id == TAG_TEMPLATE
            && let Some(&after) = ends.get(&node.parent).and_then(|stack| stack.last())
        {
            boundaries.insert(i, after);
        }
    }
    let mut moves = HashMap::new();
    let mut skip = HashMap::new();
    for part in html.split("$R").skip(1) {
        let slot = part.starts_with("S(\"");
        if !slot && !part.starts_with("C(\"") {
            continue;
        }
        let Some((a, tail)) = part[3..].split_once("\",\"") else {
            continue;
        };
        let Some((b, _)) = tail.split_once('"') else {
            continue;
        };
        let (target, segment) = if slot { (b, a) } else { (a, b) };
        let (Some(&t), Some(&sidx)) = (ids.get(target), ids.get(segment)) else {
            continue;
        };
        if n[t].tag_id != TAG_TEMPLATE
            || n[sidx].tag_id != TAG_DIV
            || n[sidx].range(sidx).contains(&t)
            || skip.contains_key(&sidx)
            || moves.contains_key(&t)
        {
            continue;
        }
        let end = n[t].end as usize;
        let after = if slot {
            end
        } else {
            boundaries.get(&t).copied().unwrap_or(end)
        };
        moves.insert(t, (sidx + 1, n[sidx].end as usize, after));
        skip.insert(sidx, n[sidx].end as usize);
    }
    // Sanitized streams can retain boundary pairs after scripts are removed.
    for (t, node) in n.iter().enumerate() {
        if node.tag_id != TAG_TEMPLATE {
            continue;
        }
        let Some(id) = node.attr(s, attrs, "id") else {
            continue;
        };
        let Some(suffix) = id.strip_prefix("B:").or_else(|| id.strip_prefix("P:")) else {
            continue;
        };
        if moves.contains_key(&t) {
            continue;
        }
        let Some(&seg) = ids.get(format!("S:{suffix}").as_str()) else {
            continue;
        };
        if n[seg].tag_id != TAG_DIV
            || n[seg].attr(s, attrs, "hidden").is_none()
            || n[seg].range(seg).contains(&t)
            || skip.contains_key(&seg)
        {
            continue;
        }
        let mut after = n[t].end as usize;
        if id.starts_with("B:")
            && let Some(&end) = boundaries.get(&t)
        {
            after = end;
        } else if id.starts_with("B:")
            && let Some(x) = n.get(after)
            && x.parent == n[t].parent
            && x.kind == 0
            && n.get(after + 1).is_some_and(|child| {
                child.kind == 1
                    && child.parent as usize == after
                    && child.data.get(s).trim_start().starts_with("Loading")
            })
        {
            after = x.end as usize;
        }
        moves.insert(t, (seg + 1, n[seg].end as usize, after));
        skip.insert(seg, n[seg].end as usize);
    }
    if moves.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(n.len());
    let mut stack = vec![(0, n.len(), 0usize)];
    let mut seen = vec![false; n.len()];
    while let Some((mut i, end, parent)) = stack.pop() {
        if i == end {
            out[parent] = Node {
                end: out.len() as u32,
                ..out[parent]
            };
            continue;
        }
        if i > end || seen[i] {
            return None;
        }
        seen[i] = true;
        if let Some(&next) = skip.get(&i) {
            i = next;
            stack.push((i, end, parent));
            continue;
        }
        if let Some(&(start, stop, next)) = moves.get(&i) {
            stack.push((next, end, parent));
            stack.push((start, stop, parent));
            continue;
        }
        let next = n[i].end as usize;
        let idx = out.len();
        out.push(Node {
            rank: if n[i].tag_id == TAG_SCRIPT {
                n[i].rank
            } else {
                0
            },
            parent: parent as u32,
            end: idx as u32 + 1,
            ..n[i]
        });
        if i != 0 {
            stack.push((next, end, parent));
        }
        stack.push((i + 1, next, idx));
    }
    Some(out)
}

fn tree<T>(
    html: &str,
    run: impl FnOnce(Source<'_>, &mut [Node], &[Attr]) -> Result<T>,
) -> Result<T> {
    with_arena(html, |nodes, attrs| {
        let pre_scanned = nodes[0].traits != 0;
        nodes[0].traits = 0;
        // Every `&`/NUL plus lowercased names lands in `source`; size it once.
        // The exact count pays off only with the SIMD find; scalar pages estimate.
        let expandable = if super::native_active() {
            let b = html.as_bytes();
            let count = |needle: u8| {
                let (mut n, mut i) = (0, 0);
                while i < b.len() {
                    let hit = super::find_byte(&b[i..], needle);
                    if hit == b.len() - i {
                        break;
                    }
                    i += hit + 1;
                    n += 1;
                }
                n
            };
            count(b'&') * 10 + count(0) * 4 + b.len() / 64 + 256
        } else {
            html.len() / 32 + 256
        };
        let mut source = String::with_capacity(expandable.min(4 << 20));
        let mut has_template = false;
        let mut has_bp_template = false;
        for i in 1..nodes.len() {
            // Before sibling linking, prev identifies a previously normalized subtree.
            let original = nodes[i].prev as usize;
            if original != 0 {
                nodes[i].data = nodes[original].data;
                nodes[i].bits = nodes[original].bits;
                if nodes[i].tag_id == TAG_TEMPLATE && (!pre_scanned || nodes[i].traits & 16 != 0) {
                    has_template = true;
                    has_bp_template |= (nodes[i].traits & (8 | 2)) != 0;
                }
                if nodes[i].kind == 0 {
                    let parent = nodes[i].parent as usize;
                    let previous = nodes[parent].traits as usize;
                    nodes[i].prev = previous as u32;
                    if previous != 0 {
                        nodes[previous].last = 0;
                    }
                    nodes[i].last = 1;
                    nodes[parent].traits = i as u32;
                } else {
                    nodes[i].prev = 0;
                }
                nodes[i].traits = 0;
                continue;
            }
            let traits = nodes[i].traits;
            nodes[i].traits = 0;
            let node = &mut nodes[i];
            if node.kind == 1 {
                if !pre_scanned || traits & 1 != 0 {
                    normalize(html, &mut source, &mut node.data, false)?;
                }
                continue;
            }
            if node.kind == 0 {
                if !pre_scanned || traits & 4 != 0 {
                    let raw = node.data.get(html.into());
                    let bytes = raw.as_bytes();
                    let mut has_upper = false;
                    for &b in bytes {
                        if b.is_ascii_uppercase() {
                            has_upper = true;
                            break;
                        }
                    }
                    if has_upper {
                        let start = source.len();
                        source.push_str(raw);
                        source[start..].make_ascii_lowercase();
                        if source.len() >= u32::MAX as usize - html.len() {
                            return Err(LARGE);
                        }
                        node.data = Span::new(html.len() + start, html.len() + source.len());
                    }
                }
                if node.count != 0 {
                    if node.tag_id == TAG_TEMPLATE && (!pre_scanned || traits & 16 != 0) {
                        has_template = true;
                        has_bp_template |= !pre_scanned || (traits & (8 | 2)) != 0;
                    }
                    if !pre_scanned || traits & 2 != 0 {
                        let mut changed = false;
                        for a in &mut attrs[node.first as usize..(node.first + node.count) as usize]
                        {
                            let before = a.value.off;
                            normalize(html, &mut source, &mut a.value, true)?;
                            changed |= before != a.value.off
                                && ["id", "class"]
                                    .iter()
                                    .any(|k| a.key.get(html.into()).eq_ignore_ascii_case(k));
                        }
                        if changed {
                            node.bits = fallback::dom::names(
                                *node,
                                Source {
                                    html,
                                    decoded: &source,
                                },
                                attrs,
                            );
                        }
                    }
                }
                let parent = node.parent as usize;
                let previous = nodes[parent].traits as usize;
                nodes[i].prev = previous as u32;
                if previous != 0 {
                    nodes[previous].last = 0;
                }
                nodes[i].last = 1;
                nodes[parent].traits = i as u32;
            }
        }
        let s = Source {
            html,
            decoded: &source,
        };
        let mut placed = if has_template
            && (has_bp_template
                || (super::scan_marks(html.as_bytes()) & 8 != 0 && has_stream_markers(html)))
        {
            streamed(s, html, nodes, attrs)
        } else {
            None
        };
        let nodes = if let Some(p) = placed.as_deref_mut() {
            for x in p.iter_mut() {
                x.traits = 0;
                x.last = 0;
                x.prev = 0;
            }
            for i in 1..p.len() {
                if p[i].kind != 0 {
                    continue;
                }
                let parent = p[i].parent as usize;
                let previous = p[parent].traits as usize;
                p[i].prev = previous as u32;
                if previous != 0 {
                    p[previous].last = 0;
                }
                p[i].last = 1;
                p[parent].traits = i as u32;
            }
            p
        } else {
            nodes
        };
        run(s, nodes, attrs)
    })
}

fn path_kind(url: &str) -> i32 {
    let Some((_, address)) = url.split_once("://") else {
        return -1;
    };
    let (host, path) = address.split_once('/').unwrap_or((address, ""));
    let label = host.split('.').next().unwrap_or("").to_ascii_lowercase();
    if matches!(
        label.as_str(),
        "forum"
            | "forums"
            | "community"
            | "discuss"
            | "discussion"
            | "discussions"
            | "boards"
            | "answers"
            | "talk"
    ) {
        return 3;
    }
    let mut kind = -1;
    let mut count = 0;
    let path = path
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut last = "";
    let mut segments = path.split('/').filter(|p| !p.is_empty());
    while let Some(part) = segments.next() {
        count += 1;
        last = part;
        let next = match part {
            "forum" | "forums" | "thread" | "threads" | "questions" | "discussion"
            | "discussions" | "comments" | "showthread.php" | "viewtopic.php" | "showtopic"
            | "talk" => 3,
            "topic" | "t" if segments.clone().any(|x| x.as_bytes()[0].is_ascii_digit()) => 3,
            "docs" | "doc" | "documentation" | "reference" | "manual" | "api" | "handbook"
            | "man" => 1,
            "product" | "products" | "p" | "dp" | "itm" | "pdp" | "pd" | "item" | "ip" | "app" => 6,
            "collections" | "collection" | "category" | "categories" | "c" | "cat" | "shop"
            | "browse" | "b" | "departments" => 4,
            "tag" | "tags" | "topics" | "search" | "jobs" | "list" | "lists" | "chart" => 5,
            "blog" | "blogs" | "news" | "article" | "articles" | "post" | "posts" | "story"
            | "stories" | "insights" | "learn" | "guides" | "wiki" => 0,
            "services" | "service" | "solutions" | "pricing" | "features" | "platform"
            | "about" => 2,
            _ => continue,
        };
        if !matches!(kind, 1 | 3) && (kind != 0 || matches!(next, 4 | 5)) {
            kind = next;
        }
    }
    if kind == -1 && matches!(label.as_str(), "doc" | "docs" | "developer" | "developers") {
        return 1;
    }
    if count == 0 && !address.contains('?') {
        return -2;
    }
    if kind == 6 && matches!(last, "product" | "products") {
        return 4;
    }
    if kind == 0 && count == 1 && matches!(last, "blog" | "news" | "articles" | "insights") {
        return 5;
    }
    if kind == -1 && last.matches('-').count() >= 4 {
        return 0;
    }
    kind
}
fn json_hints(json: &str) -> u32 {
    let mut bits = 0;
    for part in json.split("\"@type\"").skip(1) {
        let value = part.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ':');
        let array = value.starts_with('[');
        let mut rest = value.trim_start_matches('[').trim_start();
        while let Some((name, tail)) = rest.strip_prefix('"').and_then(|s| s.split_once('"')) {
            bits |= match name.rsplit('/').next().unwrap_or("") {
                "QAPage" | "DiscussionForumPosting" => 1,
                "AggregateOffer" => 4,
                "CollectionPage" | "OfferCatalog" => 8,
                "ItemList" => 32,
                "Product" | "ProductGroup" => 64,
                "Article" | "BlogPosting" | "NewsArticle" | "ReportageNewsArticle" => 128,
                _ => 0,
            };
            if !array {
                break;
            }
            let Some(next) = tail.trim_start().strip_prefix(',') else {
                break;
            };
            rest = next.trim_start();
        }
    }
    bits
}
#[inline]
fn is_ascii_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

// True when ASCII whitespace splitting matches Unicode for this input:
// pure ASCII and no \v, the one ASCII byte that is Unicode- but not ASCII-whitespace.
#[inline]
fn ascii_ws_safe(b: &[u8]) -> bool {
    b.iter().all(|&c| c < 128) && !b.contains(&0x0b)
}

// Byte-scan trim; edges touching multi-byte whitespace defer to std.
#[inline]
fn trim_fast(s: &str) -> &str {
    let b = s.as_bytes();
    let Some(start) = b.iter().position(|&c| !is_ascii_ws(c)) else {
        return "";
    };
    let end = b
        .iter()
        .rposition(|&c| !is_ascii_ws(c))
        .map_or(0, |p| p + 1);
    if b[start] >= 128 || b[end - 1] >= 128 {
        return s.trim();
    }
    &s[start..end]
}

#[inline]
fn trim_start_fast(s: &str) -> &str {
    let b = s.as_bytes();
    if b.first().is_some_and(|&c| c >= 128) {
        return s.trim_start();
    }
    let mut i = 0;
    while i < b.len() && is_ascii_ws(b[i]) {
        i += 1;
    }
    if i == 0 {
        return s;
    }
    let rest = &s[i..];
    if rest.as_bytes().first().is_some_and(|&c| c >= 128) {
        rest.trim_start()
    } else {
        rest
    }
}

#[inline]
fn trim_end_fast(s: &str) -> &str {
    let b = s.as_bytes();
    match b.iter().rposition(|&c| !is_ascii_ws(c)) {
        None => "",
        Some(p) if b[p] >= 128 => s.trim_end(),
        Some(p) => &s[..p + 1],
    }
}

// Single-String whitespace collapse; replaces collect::<Vec<_>>().join(" ").
fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    // For \v-free ASCII input the ASCII and Unicode whitespace sets coincide.
    if ascii_ws_safe(s.as_bytes()) {
        for word in s.split_ascii_whitespace() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(word);
        }
    } else {
        for word in s.split_whitespace() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(word);
        }
    }
    out
}

#[inline]
fn weigh_fast(bytes: &[u8], native: bool) -> (usize, usize) {
    if bytes.len() == 1 {
        let count = usize::from(bytes[0] > 32);
        return (count, count);
    }
    if bytes.len() < 64 {
        let mut ascii = 0u8;
        let mut weight = 0usize;
        for &b in bytes {
            ascii |= b;
            weight += usize::from(b > 32);
        }
        if ascii < 128 {
            return (weight, weight);
        }
        return fallback::weigh_utf8(bytes);
    }
    weigh_utf8_with(bytes, native)
}

#[inline]
fn price(text: &str) -> bool {
    if !text.bytes().any(|b| b.is_ascii_digit()) {
        return false;
    }
    if text.is_ascii() {
        return text.as_bytes().contains(&b'$') || text.trim_end().ends_with("kr");
    }
    text.contains(['$', '€', '£', '¥', '￥', '₹', '円']) || {
        let trimmed = text.trim_end();
        trimmed.ends_with("kr") || trimmed.ends_with("zł")
    }
}
const TAG_BASE_FLAGS: [u32; 128] = {
    let mut t = [0u32; 128];
    let block = [
        TAG_DIV,
        TAG_SECTION,
        TAG_ARTICLE,
        TAG_MAIN,
        TAG_P,
        TAG_LI,
        TAG_TD,
        TAG_TH,
        TAG_BLOCKQUOTE,
        TAG_PRE,
        TAG_UL,
        TAG_OL,
        TAG_DL,
        TAG_TABLE,
        TAG_ADDRESS,
        TAG_FIGURE,
        TAG_FIGCAPTION,
        TAG_DT,
        TAG_DD,
        TAG_ASIDE,
        TAG_HEADER,
        TAG_FOOTER,
        TAG_H1,
        TAG_H2,
        TAG_H3,
        TAG_H4,
        TAG_H5,
        TAG_H6,
    ];
    let mut i = 0;
    while i < block.len() {
        t[block[i] as usize] |= F_BLOCK;
        i += 1;
    }
    let nonc = [
        TAG_P,
        TAG_PRE,
        TAG_UL,
        TAG_OL,
        TAG_DL,
        TAG_TABLE,
        TAG_BLOCKQUOTE,
        TAG_A,
        TAG_H1,
        TAG_H2,
        TAG_H3,
        TAG_H4,
        TAG_H5,
        TAG_H6,
        TAG_LI,
        TAG_TD,
        TAG_TH,
        TAG_TR,
        TAG_CODE,
        TAG_MATH,
    ];
    i = 0;
    while i < nonc.len() {
        t[nonc[i] as usize] |= F_NONCONTAINER;
        i += 1;
    }
    t[TAG_SECTION as usize] |= F_GRID;
    t[TAG_DIV as usize] |= F_GRID;
    t[TAG_UL as usize] |= F_GRID;
    t
};

fn survey(
    s: Source<'_>,
    n: &mut [Node],
    attrs: &[Attr],
    url: &str,
    skip_links: bool,
) -> (Vec<Fact>, Signals, ParsedHtml) {
    let mut doc = ParsedHtml::default();
    let mut sig = Signals {
        path: path_kind(url),
        ..Signals::default()
    };
    let mut facts = vec![Fact::default(); n.len()];
    n[0].traits = 0;
    let mut ignored = 0;
    let mut in_p = 0;
    let mut in_math = 0;
    let mut panel_end = 0;
    let mut detail_end = 0;
    let mut price_properties = 0;
    let mut has_tex = None;
    let mut heading_end = 0;
    let mut previous_json = "";
    let mut og_title = false;
    let native = super::native_active();
    for i in 1..n.len() {
        let node = n[i];
        n[i].traits = 0;
        let parent = node.parent as usize;

        let pf = facts[parent].flags;
        let mut flags = pf & (F_IN_LINK | F_IN_PRE | F_IN_CONTENT);
        if pf & F_LINK != 0 {
            flags |= F_IN_LINK
        }
        if pf & F_PRE != 0 {
            flags |= F_IN_PRE
        }
        if pf & (F_MAIN | F_ARTICLE) != 0 {
            flags |= F_IN_CONTENT
        }
        if node.kind != 0 {
            if node.kind == 3 || i < ignored {
                facts[i].flags = F_IGNORE;
                continue;
            }
            let text = node.data.bytes(s);
            let (weight, chars) = weigh_fast(text, native);
            doc.text_bytes += text.len() as u64;
            if flags & F_IN_LINK != 0 {
                doc.link_text_bytes += text.len() as u64;
                sig.linked += chars as u64;
            } else {
                sig.own += chars as u64;
                if i < in_p {
                    sig.paragraphs += chars as u64;
                }
            }
            if (2..24).contains(&chars)
                && text.iter().any(u8::is_ascii_digit)
                && price(node.data.get(s))
            {
                flags |= F_PRICE;
                sig.prices += 1;
            }
            if !doc.description.is_empty()
                && text.len() >= doc.description.len()
                && node.data.get(s).trim() == doc.description
            {
                facts[parent].flags |= F_DESCRIPTION
            }
            facts[i] = Fact {
                flags,
                weight: weight.min(u32::MAX as usize) as u32,
            };
            continue;
        }
        let tag = node.tag_id;
        if node.count == 0 && i >= in_math && i >= detail_end {
            let plain = match tag {
                TAG_SPAN | TAG_EM | TAG_STRONG | TAG_B | TAG_I | TAG_BR | TAG_SMALL => 0,
                TAG_DIV => {
                    F_BLOCK
                        | F_GRID
                        | if n[parent].tag_id == TAG_OL {
                            0
                        } else {
                            F_LINE
                        }
                }
                TAG_P => {
                    in_p = node.end as usize;
                    let italic = if matches!(n.get(i + 1).map(|x| x.tag_id), Some(TAG_I | TAG_EM)) {
                        F_ITALIC
                    } else {
                        0
                    };
                    F_BLOCK
                        | F_NONCONTAINER
                        | italic
                        | if n[parent].tag_id == TAG_OL {
                            0
                        } else {
                            F_LINE
                        }
                }
                TAG_LI => {
                    n[i].traits |= T_LIST_ITEM;
                    F_BLOCK
                        | F_NONCONTAINER
                        | if n[parent].tag_id == TAG_OL {
                            0
                        } else {
                            F_LINE
                        }
                }
                TAG_TR => F_NONCONTAINER,
                TAG_TD | TAG_TH | TAG_UL | TAG_OL | TAG_DL | TAG_TABLE => {
                    F_BLOCK
                        | F_NONCONTAINER
                        | if tag == TAG_UL {
                            F_GRID
                        } else if tag == TAG_TABLE {
                            F_MEDIA
                        } else {
                            0
                        }
                }
                TAG_H2 | TAG_H3 | TAG_H4 | TAG_H5 | TAG_H6 => {
                    heading_end = node.end as usize;
                    F_BLOCK | F_NONCONTAINER | F_HEADING
                }
                TAG_CODE => {
                    if flags & F_IN_PRE == 0 {
                        sig.code += 1;
                    }
                    F_NONCONTAINER
                }
                TAG_NAV => F_NAV,
                TAG_FOOTER => {
                    F_BLOCK
                        | if n[parent].tag_id != TAG_BLOCKQUOTE {
                            F_NAV
                        } else {
                            0
                        }
                }
                TAG_HEADER => F_BLOCK | F_HEADER,
                TAG_ASIDE => F_BLOCK | F_ASIDE,
                TAG_PRE => {
                    sig.code += 1;
                    F_BLOCK | F_NONCONTAINER | F_PRE
                }
                TAG_BLOCKQUOTE => F_BLOCK | F_NONCONTAINER | F_QUOTE,
                TAG_H1 => {
                    heading_end = node.end as usize;
                    F_BLOCK | F_NONCONTAINER | F_HEADING | F_H1
                }
                TAG_SECTION => F_BLOCK | F_GRID,
                TAG_FIGCAPTION => F_BLOCK | F_CAPTION,
                TAG_TIME => F_TIME,
                TAG_ARTICLE => {
                    sig.articles += 1;
                    F_BLOCK | F_ARTICLE
                }
                _ => u32::MAX,
            };
            if plain != u32::MAX {
                n[i].bits |= n[parent].bits & V_TESTIMONIAL;
                doc.tag_count += 1;
                facts[i].flags = flags | plain;
                continue;
            }
        }
        let parent_tag = n[parent].tag_id;
        let (
            mut role,
            mut typ,
            mut content,
            mut href,
            mut rel,
            mut id,
            mut class,
            mut prop,
            mut item,
        ) = ("", "", "", "", "", "", "", "", "");
        let (
            mut datetime,
            mut style,
            mut aria_hidden,
            mut lang,
            mut xml_lang,
            mut name,
            mut property,
            mut http_equiv,
            mut hreflang,
            mut hidden,
            mut label_for,
        ) = ("", "", "", None, "", "", "", "", "", None, false);
        for a in node.attrs(attrs).iter().rev() {
            if a.key.len < 2 || a.key.len > 11 {
                continue;
            }
            let kb = a.key.bytes(s);
            match kb.len() {
                2 if kb.eq_ignore_ascii_case(b"id") => id = a.value.get(s),
                3 => {
                    if kb.eq_ignore_ascii_case(b"rel") {
                        rel = a.value.get(s);
                    } else if kb.eq_ignore_ascii_case(b"for") {
                        label_for = true;
                    }
                }
                4 => match kb[0] | 32 {
                    b'r' if kb.eq_ignore_ascii_case(b"role") => role = a.value.get(s),
                    b't' if kb.eq_ignore_ascii_case(b"type") => typ = a.value.get(s),
                    b'h' if kb.eq_ignore_ascii_case(b"href") => href = a.value.get(s),
                    b'l' if kb.eq_ignore_ascii_case(b"lang") => lang = Some(a.value.get(s)),
                    b'n' if kb.eq_ignore_ascii_case(b"name") => name = a.value.get(s),
                    _ => {}
                },
                5 => match kb[0] | 32 {
                    b'c' if kb.eq_ignore_ascii_case(b"class") => class = a.value.get(s),
                    b's' if kb.eq_ignore_ascii_case(b"style") => style = a.value.get(s),
                    _ => {}
                },
                6 if kb.eq_ignore_ascii_case(b"hidden") => hidden = Some(a.value.get(s)),
                7 if kb.eq_ignore_ascii_case(b"content") => content = a.value.get(s),
                8 => match kb[0] | 32 {
                    b'i' => {
                        if kb.eq_ignore_ascii_case(b"itemprop") {
                            prop = a.value.get(s);
                        } else if kb.eq_ignore_ascii_case(b"itemtype") {
                            item = a.value.get(s);
                        }
                    }
                    b'd' if kb.eq_ignore_ascii_case(b"datetime") => datetime = a.value.get(s),
                    b'x' if kb.eq_ignore_ascii_case(b"xml:lang") => xml_lang = a.value.get(s),
                    b'p' if kb.eq_ignore_ascii_case(b"property") => property = a.value.get(s),
                    b'h' if kb.eq_ignore_ascii_case(b"hreflang") => hreflang = a.value.get(s),
                    _ => {}
                },
                10 if kb.eq_ignore_ascii_case(b"http-equiv") => http_equiv = a.value.get(s),
                11 if kb.eq_ignore_ascii_case(b"aria-hidden") => aria_hidden = a.value.get(s),
                _ => {}
            }
        }
        let href = if href.is_empty() { "" } else { href.trim() };
        if tag == TAG_LI {
            n[i].traits |= T_LIST_ITEM;
        }
        if matches!(tag, TAG_HTML | TAG_BODY | TAG_MAIN | TAG_ARTICLE) {
            n[i].bits = if tag == TAG_ARTICLE {
                node.bits & V_POST
            } else {
                0
            };
        }
        n[i].bits |= n[parent].bits & V_TESTIMONIAL;
        if !role.is_empty() && matches!(role, "tablist" | "banner") {
            n[i].bits |= V_LINKS;
        }
        let bits = node.bits;
        if class.starts_with("MathJax")
            && *has_tex.get_or_insert_with(|| s.html.contains("math/tex"))
        {
            flags |= F_IGNORE;
        }
        doc.tag_count += 1;
        doc.max_tag_attrs = doc.max_tag_attrs.max(node.count as u64);
        if node.count != 0 {
            if !id.is_empty() {
                doc.has_spa_root |= matches!(id, "__next" | "__nuxt" | "root" | "app");
                if id.starts_with("S:") {
                    flags |= F_PANEL;
                }
            }
            if matches!(tag, TAG_BODY | TAG_HTML) {
                if bits & V_NAMES_FORUM != 0 {
                    sig.forum += 2
                } else if bits & V_NAMES_THREAD != 0 {
                    sig.forum += 1
                }
            } else if bits != 0 {
                sig.posts += u64::from(bits & V_POST != 0 && bits & V_POST_PART != 0);
                sig.products += u64::from(bits & V_PRODUCT != 0 && bits & V_PRODUCT_PART != 0);
                sig.carts += u64::from(bits & V_CART != 0);
                sig.manual += u64::from(bits & V_MANUAL != 0);
            }
            if !item.is_empty() {
                let item = item.rsplit('/').next().unwrap_or("");
                if matches!(item, "DiscussionForumPosting" | "QAPage") {
                    sig.hints |= 1
                } else if item == "Product" {
                    sig.products += 1
                } else if item == "Answer" {
                    sig.hints |= 256;
                } else if item == "Person" {
                    flags |= F_PERSON
                }
            }
            if !prop.is_empty() {
                for property in prop.split_ascii_whitespace() {
                    let value = if content.is_empty() {
                        datetime
                    } else {
                        content
                    };
                    if property == "datePublished" && doc.published.is_empty() {
                        doc.published = value.to_owned()
                    }
                    if property == "dateModified" && doc.modified.is_empty() {
                        doc.modified = value.to_owned()
                    }
                }
                if prop == "articleBody" {
                    sig.hints |= 128;
                    flags |= F_BODY;
                } else if prop == "price" {
                    price_properties += 1;
                    flags |= F_PRICE
                }
            }
            if bits & V_TEXT_BODY != 0 {
                flags |= F_BODY
            }
            if bits & V_CAPTION != 0 {
                flags |= F_CAPTION;
            }
            if !role.is_empty() {
                if matches!(role, "tabpanel" | "region") {
                    flags |= F_PANEL
                } else if matches!(
                    role,
                    "navigation"
                        | "contentinfo"
                        | "dialog"
                        | "alertdialog"
                        | "menu"
                        | "menubar"
                        | "search"
                        | "toolbar"
                        | "complementary"
                        | "tooltip"
                ) {
                    flags |= F_NAV
                }
            }
            if !matches!(tag, TAG_HTML | TAG_BODY | TAG_MAIN) {
                let hidden_style = if style.len() < 12 {
                    false
                } else {
                    style.split(';').any(|decl| {
                        let Some((key, value)) = decl.split_once(':') else {
                            return false;
                        };
                        let key = key.trim();
                        let value = value.split('!').next().unwrap_or("").trim();
                        (key.eq_ignore_ascii_case("display") && value.eq_ignore_ascii_case("none"))
                            || (key.eq_ignore_ascii_case("visibility")
                                && value.eq_ignore_ascii_case("hidden"))
                    })
                };
                if (class.len() >= 4
                    && class.contains("hide")
                    && class.split_ascii_whitespace().any(|token| token == "hide"))
                    || hidden.is_some_and(|v| v != "until-found")
                    || (tag != TAG_IMG && !(tag == TAG_A && i < in_p) && aria_hidden == "true")
                    || hidden_style
                {
                    flags |= F_HIDDEN
                }
            }
        }
        if role == "main" || tag == TAG_MAIN {
            flags |= F_MAIN;
            doc.has_main_tag = true
        }
        flags |= TAG_BASE_FLAGS[tag as usize];
        if matches!(tag, TAG_LI | TAG_P | TAG_DIV) && parent_tag != TAG_OL {
            flags |= F_LINE
        }
        if flags & F_IN_PRE != 0 && bits & V_GUTTER != 0 && tag != TAG_CODE
            || tag == TAG_SUP && bits & V_REFERENCE != 0
        {
            flags |= F_IGNORE
        }
        match tag {
            TAG_HTML => doc.language = lang.unwrap_or(xml_lang).replace('_', "-"),
            TAG_BASE if doc.base_href.is_empty() => doc.base_href = href.to_owned(),
            TAG_TITLE => {
                if !og_title && i + 1 < node.end as usize {
                    let next = trim_fast(n[i + 1].data.get(s));
                    if !next.is_empty() {
                        if next.is_ascii() && !next.bytes().any(|b| b < 32) && !next.contains("  ")
                        {
                            doc.title = next.to_owned();
                        } else {
                            doc.title = collapse_ws(next);
                        }
                    }
                }
                flags |= F_IGNORE;
            }
            TAG_META => {
                let mut key = name;
                if key.is_empty() {
                    key = property
                }
                if key.is_empty() {
                    key = http_equiv
                }
                let mut key_buf = [0u8; 32];
                let key = if key.len() <= 32 {
                    key_buf[..key.len()].copy_from_slice(key.as_bytes());
                    key_buf[..key.len()].make_ascii_lowercase();
                    &key_buf[..key.len()]
                } else {
                    b""
                };
                if key == b"og:title" && !content.is_empty() && !og_title {
                    og_title = true;
                    doc.title = content.trim().to_owned()
                }

                if key == b"article:published_time" {
                    sig.hints |= 512;
                }
                let field = match key {
                    b"description" | b"og:description" | b"twitter:description" => {
                        Some(&mut doc.description)
                    }
                    b"og:title" | b"twitter:title" => Some(&mut doc.title),
                    b"author" | b"article:author" | b"dc.creator" | b"citation_author"
                    | b"parsely-author"
                        if !content.contains("://") =>
                    {
                        Some(&mut doc.author)
                    }
                    b"content-language" | b"og:locale" => Some(&mut doc.language),
                    b"date" | b"article:published_time" | b"publish-date" => {
                        Some(&mut doc.published)
                    }
                    b"article:modified_time" | b"last-modified" => Some(&mut doc.modified),
                    b"og:image" | b"twitter:image" => Some(&mut doc.image),
                    b"og:site_name" => Some(&mut doc.site_name),
                    b"og:url" => Some(&mut doc.og_url),
                    b"og:type" => Some(&mut doc.og_type),
                    b"article:section" => Some(&mut doc.section),
                    b"robots" | b"rustcrawl" => {
                        let (index, follow) = fallback::robots_flags(content);
                        doc.noindex |= index;
                        doc.nofollow |= follow;
                        Some(&mut doc.robots)
                    }
                    b"generator" => {
                        let has_ci = |needle: &[u8]| {
                            content.len() >= needle.len()
                                && content
                                    .as_bytes()
                                    .windows(needle.len())
                                    .any(|w| w.eq_ignore_ascii_case(needle))
                        };
                        if [
                            &b"discourse"[..],
                            b"phpbb",
                            b"vbulletin",
                            b"xenforo",
                            b"flarum",
                            b"nodebb",
                            b"mybb",
                            b"simple machines",
                        ]
                        .iter()
                        .any(|w| has_ci(w))
                        {
                            sig.forum += 2;
                        }
                        if [
                            &b"docusaurus"[..],
                            b"mkdocs",
                            b"sphinx",
                            b"gitbook",
                            b"vitepress",
                            b"mdbook",
                            b"starlight",
                            b"docutils",
                            b"antora",
                        ]
                        .iter()
                        .any(|w| has_ci(w))
                        {
                            sig.manual += 100;
                        }
                        None
                    }
                    _ => None,
                };
                if let Some(dst) = field
                    && dst.is_empty()
                {
                    *dst = content.trim().to_owned();
                }
                if http_equiv.eq_ignore_ascii_case("refresh")
                    && let Some((_, v)) = content.split_once('=')
                {
                    doc.meta_refresh = v.trim().trim_matches(['\'', '"']).to_owned();
                }
            }
            TAG_LINK if render::safe_url(href) => {
                for token in rel.split_ascii_whitespace() {
                    if token.eq_ignore_ascii_case("canonical") && doc.canonical.is_empty() {
                        doc.canonical = href.to_owned();
                    }
                    if token.eq_ignore_ascii_case("alternate") {
                        if !hreflang.is_empty() {
                            doc.alternates.push((hreflang.to_owned(), href.to_owned()));
                        }
                        if typ.contains("rss") || typ.contains("atom") || typ.contains("feed+json")
                        {
                            doc.feeds.push(href.to_owned())
                        }
                    }
                }
            }
            TAG_SCRIPT => {
                doc.script_count += 1;
                doc.script_bytes += node.rank as u64;
                if typ.eq_ignore_ascii_case("application/ld+json") {
                    doc.has_json_ld = true;
                    let next = if i + 1 < node.end as usize {
                        n[i + 1].data.get(s)
                    } else {
                        ""
                    };
                    let json = next.trim();
                    if !json.is_empty() {
                        if previous_json != json {
                            sig.hints |= json_hints(json);
                            previous_json = json;
                        }
                        doc.json_ld.push(json.to_owned());
                    }
                }
                if !typ
                    .get(..8)
                    .is_some_and(|v| v.eq_ignore_ascii_case("math/tex"))
                {
                    flags |= F_IGNORE
                }
            }
            TAG_STYLE | TAG_SVG | TAG_TEMPLATE | TAG_IFRAME | TAG_OBJECT | TAG_CANVAS
            | TAG_AUDIO | TAG_VIDEO | TAG_HEAD => flags |= F_IGNORE,
            TAG_NOSCRIPT => {
                flags |= F_FALLBACK;
                if i + 1 < node.end as usize {
                    let next = n[i + 1].data.get(s);
                    if next.len() < 200 && next.to_ascii_lowercase().contains("enable javascript") {
                        flags |= F_NAV;
                    }
                }
            }
            TAG_A | TAG_AREA => {
                if doc.author.is_empty()
                    && !rel.is_empty()
                    && rel
                        .split_ascii_whitespace()
                        .any(|r| r.eq_ignore_ascii_case("author"))
                    && i + 1 < node.end as usize
                    && n[i + 1].kind == 1
                {
                    doc.author = trim_fast(n[i + 1].data.get(s)).to_owned();
                }
                flags |= F_LINK;
                doc.anchor_count += 1;
                if !skip_links
                    && !href.is_empty()
                    && !href.starts_with('#')
                    && !href.starts_with("mailto:")
                    && render::safe_url(href)
                {
                    if doc.links.is_empty() {
                        doc.links.reserve(32);
                    }
                    doc.links.push((
                        !rel.is_empty()
                            && rel.split_ascii_whitespace().any(|v| {
                                v.eq_ignore_ascii_case("nofollow") || v.eq_ignore_ascii_case("ugc")
                            }),
                        href.to_owned(),
                    ));
                }
                let path = href.split(['?', '#']).next().unwrap_or("");
                if let Some((_, ext)) = path.rsplit_once('.')
                    && matches!(ext.len(), 3 | 4)
                    && ["pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "csv"]
                        .iter()
                        .any(|v| ext.eq_ignore_ascii_case(v))
                {
                    flags |= F_SOURCE
                }
            }
            TAG_CITE => flags |= F_SOURCE,
            TAG_NAV | TAG_SEARCH | TAG_DIALOG | TAG_TEXTAREA | TAG_DATALIST | TAG_OPTION
            | TAG_RP => flags |= F_NAV,
            TAG_BUTTON if i >= heading_end => flags |= F_NAV,
            TAG_LABEL if label_for => flags |= F_NAV,
            TAG_INPUT if typ.eq_ignore_ascii_case("hidden") => flags |= F_IGNORE,
            TAG_FOOTER if parent_tag != TAG_BLOCKQUOTE => flags |= F_NAV,
            TAG_INPUT | TAG_SELECT => flags |= F_FIELD | F_NAV,
            TAG_ASIDE => flags |= F_ASIDE,
            TAG_HEADER => flags |= F_HEADER,
            TAG_ARTICLE => {
                flags |= F_ARTICLE;
                sig.articles += 1;
                if class
                    .get(..6)
                    .is_some_and(|x| x.eq_ignore_ascii_case("thread"))
                {
                    sig.forum += 2
                }
            }
            TAG_H1 => flags |= F_HEADING | F_H1,
            TAG_H2 | TAG_H3 | TAG_H4 | TAG_H5 | TAG_H6 => flags |= F_HEADING,
            TAG_P => {
                flags |= F_PARAGRAPH;
                in_p = node.end as usize;
                if matches!(n.get(i + 1).map(|x| x.tag_id), Some(TAG_I | TAG_EM)) {
                    flags |= F_ITALIC
                }
            }
            TAG_PRE => {
                flags |= F_PRE;
                sig.code += 1;
            }
            TAG_CODE if flags & F_IN_PRE == 0 => sig.code += 1,
            TAG_BLOCKQUOTE => flags |= F_QUOTE,
            TAG_TIME => flags |= F_TIME,
            TAG_FIGCAPTION => flags |= F_CAPTION,
            TAG_MATH => {
                flags |= F_MEDIA;
                in_math = node.end as usize;
            }
            TAG_IMG | TAG_TABLE => flags |= F_MEDIA,
            _ => {}
        }
        if tag == 0 {
            let tb = node.data.bytes(s);
            if tb.ends_with(b"-popover") || tb.ends_with(b"-tooltip") {
                flags |= F_NAV;
            }
        }
        if id.starts_with("a11y-") && (id.ends_with("-message") || id.ends_with("-status")) {
            flags |= F_NAV;
        }
        if bits & V_PANEL != 0 || flags & F_PANEL != 0 {
            panel_end = panel_end.max(node.end as usize)
        }
        if i < panel_end && role == "dialog" && bits & V_MODAL == 0 && flags & F_IN_CONTENT != 0 {
            detail_end = node.end as usize;
            flags &= !F_NAV;
        }
        if i < detail_end {
            flags &= !F_ASIDE;
        }
        if flags & F_HEADING != 0 {
            heading_end = node.end as usize;
        }
        if flags & F_IGNORE != 0 {
            ignored = ignored.max(node.end as usize)
        }
        if i < in_math {
            flags &= !F_HIDDEN
        }
        facts[i].flags = flags;
    }
    if !doc.json_ld.is_empty() {
        metadata::enrich(&mut doc, og_title);
    }
    if doc.canonical.is_empty() && render::safe_url(&doc.og_url) {
        doc.canonical.clone_from(&doc.og_url)
    }
    if doc.language.contains('_') {
        doc.language = doc.language.replace('_', "-");
    }
    if !doc.description.is_empty()
        && (doc.description.bytes().any(|b| !(32..128).contains(&b))
            || doc.description.starts_with(' ')
            || doc.description.ends_with(' ')
            || doc.description.contains("  "))
    {
        doc.description = collapse_ws(&doc.description);
    }
    if sig.path == -1 {
        let kind = path_kind(&doc.canonical);
        if kind != -2 {
            sig.path = kind;
        }
    }
    if let Some((_, address)) = url.split_once("://")
        && let Some((_, path)) = address.split_once('/')
    {
        let path = path.trim_matches('/');
        if (1..=16).contains(&path.len()) && path.bytes().all(|c| c.is_ascii_alphabetic()) {
            sig.hints |= 1024;
        }
    }
    sig.hints |= if doc.og_type.eq_ignore_ascii_case("article") {
        128
    } else if doc.og_type.eq_ignore_ascii_case("product.group")
        || doc.og_type.eq_ignore_ascii_case("product:group")
    {
        2
    } else if doc.og_type.len() >= 7
        && doc
            .og_type
            .as_bytes()
            .windows(7)
            .any(|w| w.eq_ignore_ascii_case(b"product"))
    {
        16
    } else {
        0
    };

    if sig.path == -1
        && sig.prices >= 12
        && sig.carts == 0
        && price_properties == 0
        && sig.hints & (64 | 128 | 16) == 16
    {
        sig.hints |= 8 | 4;
    }
    (facts, sig, doc)
}

fn mark_context(s: Source<'_>, n: &mut [Node], attrs: &[Attr], f: &mut [Fact], doc: &ParsedHtml) {
    const OFFERS: &[&str] = &[
        "people who viewed",
        "people who bought",
        "people also",
        "customers also",
        "customers who",
        "others also",
        "others like you",
        "you may also",
        "you might also",
        "similar items",
        "similar products",
        "more like this",
        "you may like",
        "also purchased",
        "other products you",
        "related categories",
        "explore related",
        "related products",
        "related items",
        "related searches",
        "recently viewed",
        "recommended for",
        "frequently bought",
        "often bought together",
        "sponsored",
        "shop similar",
        "better together",
        "variations of this",
        "more from ",
        "complete the look",
        "compare with similar",
        "compare similar",
        "more items to",
    ];
    let mut hidden = false;
    let mut sources = false;
    for i in 1..n.len() {
        let flags = f[i].flags;
        hidden |= flags & F_HIDDEN != 0;
        sources |= flags & F_SOURCE != 0;
        if n[i].kind != 0 {
            continue;
        }
        if flags & F_BLOCK != 0 && i + 1 < n[i].end as usize {
            let text = if flags & F_HEADING != 0 {
                n[i + 1..n[i].end as usize]
                    .iter()
                    .take(12)
                    .filter(|x| x.kind == 1)
                    .map(|x| trim_fast(x.data.get(s)))
                    .find(|t| !t.is_empty())
                    .unwrap_or("")
            } else if n[i + 1].kind == 1 && f[i + 1].weight >= 2 {
                trim_fast(n[i + 1].data.get(s))
            } else {
                continue;
            };
            if text.len() >= 2
                && (text.as_bytes()[0] | 32) == b'b'
                && (text.as_bytes()[1] | 32) == b'y'
                && text
                    .split_ascii_whitespace()
                    .next()
                    .is_some_and(|word| word.eq_ignore_ascii_case("by"))
            {
                n[i].traits |= T_BYLINE;
            }
            if flags & F_HEADING != 0 {
                if !doc.description.is_empty() && text == doc.description {
                    f[i].flags |= F_DESCRIPTION
                }
                if text.len() >= 9 {
                    let starts = |list: &[&str]| {
                        list.iter().any(|w| {
                            text.get(..w.len())
                                .is_some_and(|t| t.eq_ignore_ascii_case(w))
                        })
                    };
                    let matches_offer = match text.as_bytes()[0] | 32 {
                        b'a' => starts(&["also purchased"]),
                        b'b' => starts(&["better together"]),
                        b'c' => starts(&[
                            "customers also",
                            "customers who",
                            "complete the look",
                            "compare with similar",
                            "compare similar",
                        ]),
                        b'e' => starts(&["explore related"]),
                        b'f' => starts(&["frequently bought"]),
                        b'm' => starts(&["more like this", "more from ", "more items to"]),
                        b'o' => starts(&[
                            "others also",
                            "others like you",
                            "other products you",
                            "often bought together",
                        ]),
                        b'p' => starts(&["people who viewed", "people who bought", "people also"]),
                        b'r' => starts(&[
                            "related categories",
                            "related products",
                            "related items",
                            "related searches",
                            "recently viewed",
                            "recommended for",
                        ]),
                        b's' => starts(&[
                            "similar items",
                            "similar products",
                            "sponsored",
                            "shop similar",
                        ]),
                        b'v' => starts(&["variations of this"]),
                        b'y' => starts(&["you may also", "you might also", "you may like"]),
                        _ => false,
                    };
                    let _ = OFFERS;
                    if matches_offer {
                        let mut parent = n[i].parent as usize;
                        for _ in 0..6 {
                            if parent == 0 || f[parent].flags & (F_ARTICLE | F_MAIN) != 0 {
                                break;
                            }
                            n[parent].traits |= T_RELATED;
                            let start = n[i].end as usize;
                            if n[start..n[parent].end as usize]
                                .iter()
                                .take(128)
                                .any(|x| x.kind == 1 && trim_fast(x.data.get(s)).len() >= 40)
                                || n[start..n[parent].end as usize]
                                    .iter()
                                    .take(128)
                                    .filter(|x| x.tag_id == TAG_A)
                                    .count()
                                    >= 2
                            {
                                break;
                            }
                            parent = n[parent].parent as usize;
                        }
                    }
                }
            }
        }
    }
    if sources {
        for i in (1..n.len()).rev() {
            if f[i].flags & F_SOURCE == 0 {
                continue;
            }
            let prev = n[i].prev as usize;
            if f[prev].flags & F_HEADING != 0 {
                n[prev].traits |= T_SOURCE_HEADING;
            }
            f[n[i].parent as usize].flags |= F_SOURCE;
        }
    }
    if !hidden {
        return;
    }
    let key = |x: Node| {
        Some((
            x.parent,
            x.tag_id,
            if x.tag_id == 0 { x.tag(s) } else { "" },
            x.attr(s, attrs, "class")?.split_ascii_whitespace().next()?,
        ))
    };
    // Only parents with a concealed child need a sibling lookup.
    let mut hidden_keys = HashMap::new();
    for i in 1..n.len() {
        let x = n[i];
        if f[i].flags & F_HIDDEN != 0
            && let Some(k) = key(x)
        {
            hidden_keys.insert(k, false);
            n[x.parent as usize].selected = 1;
        }
    }
    if hidden_keys.is_empty() {
        return;
    }
    for (i, &x) in n.iter().enumerate() {
        if x.kind == 0
            && f[i].flags & F_HIDDEN == 0
            && n[x.parent as usize].selected != 0
            && let Some(k) = key(x)
            && let Some(found) = hidden_keys.get_mut(&k)
        {
            *found = true;
        }
    }
    for (i, x) in n.iter_mut().enumerate() {
        if f[i].flags & F_HIDDEN != 0 && key(*x).is_some_and(|k| hidden_keys.get(&k) == Some(&true))
        {
            x.traits |= T_TWIN;
        }
    }
}

// Keep whole posts, including author and time, while excluding interleaved widgets.
fn focus_posts(n: &mut [Node], facts: &[Fact], root: usize) {
    let mut posts = Vec::new();
    let mut i = root + 1;
    let mut weight = 0u64;
    while i < n[root].end as usize {
        let node = n[i];
        if node.drop != 0 {
            i = node.end as usize;
        } else if (facts[i].flags & F_ARTICLE != 0 && node.bits & V_POST != 0)
            || (node.bits & V_TEXT_BODY != 0
                && facts[i].flags & F_IN_CONTENT == 0
                && node.bits & V_POST != 0)
        {
            posts.push(i);
            weight += facts[i..node.end as usize]
                .iter()
                .map(|f| u64::from(f.weight))
                .sum::<u64>();
            i = node.end as usize;
        } else {
            if facts[i].flags & F_ARTICLE != 0 && node.end as usize - i > 8 {
                return;
            }
            i += 1;
        }
    }
    if posts.len() < 2 || weight < 300 {
        return;
    }
    let mut i = root + 1;
    for post in posts.into_iter().chain([n[root].end as usize]) {
        while i < post {
            if n[i].end as usize <= post {
                if facts[i].flags & F_H1 == 0 {
                    n[i].drop = 1;
                }
                i = n[i].end as usize;
            } else {
                i += 1;
            }
        }
        if post < n[root].end as usize {
            i = n[post].end as usize;
        }
    }
}

fn prune_controls(
    s: Source<'_>,
    n: &mut [Node],
    attrs: &[Attr],
    facts: &[Fact],
    root: usize,
    kind: i32,
) {
    let mut i = root;
    while i < n[root].end as usize {
        if n[i].drop != 0 {
            i = n[i].end as usize;
            continue;
        }
        let node = n[i];
        let end = node.end as usize;
        if kind == 3 && node.bits & (V_SHARE | V_LINKS) == (V_SHARE | V_LINKS) {
            n[i].drop = 1;
            i = end;
            continue;
        }
        if kind == 6 && facts[i].flags & F_HEADING != 0 && end <= i + 8 {
            let title = n[i + 1..end]
                .iter()
                .find(|x| x.kind == 1)
                .map(|x| trim_fast(x.data.get(s)))
                .unwrap_or("");
            if [
                "shipping & returns",
                "delivery & returns",
                "shipping and returns",
                "delivery and returns",
            ]
            .iter()
            .any(|key| title.eq_ignore_ascii_case(key))
            {
                let mut parent = node.parent as usize;
                for _ in 0..5 {
                    if parent <= root || facts[parent].flags & (F_MAIN | F_ARTICLE) != 0 {
                        break;
                    }
                    if n[parent].attr(s, attrs, "role") == Some("dialog") {
                        n[parent].drop = 1;
                        i = n[parent].end as usize;
                        break;
                    }
                    parent = n[parent].parent as usize;
                }
                if i >= end {
                    continue;
                }
            }
        }
        if node.kind == 0
            && end == i + 2
            && n[i + 1].kind == 1
            && n[i + 1].data.len <= 32
            && facts[i].flags & F_IN_PRE == 0
        {
            let text = trim_fast(n[i + 1].data.get(s));
            let mut buf = [0u8; 32];
            buf[..text.len()].copy_from_slice(text.as_bytes());
            let key = &mut buf[..text.len()];
            key.make_ascii_lowercase();
            let control = matches!(
                &*key,
                b"skip to content"
                    | b"skip to main content"
                    | b"advertisement"
                    | b"quick view"
                    | b"quick shop"
                    | b"add to wishlist"
                    | b"link to post"
                    | b"link to comment"
                    | b"share on other sites"
                    | b"reply with quote"
                    | b"post a reply"
                    | b"report post"
                    | b"click to expand..."
                    | b"copy link"
                    | b"previous slide"
                    | b"next slide"
            ) || facts[i].flags & (F_LINK | F_IN_LINK) != 0
                && (matches!(
                    &*key,
                    b"read more"
                        | b"learn more"
                        | b"view more"
                        | b"see more"
                        | b"show more"
                        | b"view all"
                        | b"find out more"
                        | b"more info"
                        | b"shop now"
                        | b"add to cart"
                        | b"share"
                        | b"reply"
                ) || kind == 3
                    && (matches!(
                        &*key,
                        b"report" | b"permalink" | b"save" | b"embed" | b"parent" | b"view profile"
                    ) || text
                        .strip_prefix('#')
                        .is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))));
            if control {
                n[i].drop = 1;
            }
        }
        let prev = node.prev as usize;
        if prev != 0
            && node.kind == 0
            && end > i + 5
            && facts[i].flags & F_BLOCK != 0
            && n[prev].drop == 0
            && let Some(cl) = node.attr(s, attrs, "class")
            && (cl.contains("desktop") || cl.contains("mobile"))
            && let Some(other) = n[prev].attr(s, attrs, "class")
            && ((cl.contains("desktop") && other.contains("mobile"))
                || (cl.contains("mobile") && other.contains("desktop")))
        {
            let title = |j: usize| {
                n[j + 1..n[j].end as usize]
                    .iter()
                    .take(64)
                    .find(|x| x.kind == 1 && trim_fast(x.data.get(s)).len() >= 16)
                    .map(|x| trim_fast(x.data.get(s)))
            };
            if let Some(current) = title(i)
                && Some(current) == title(prev)
            {
                if end - i > n[prev].end as usize - prev {
                    n[prev].drop = 1
                } else {
                    n[i].drop = 1
                }
            }
        }
        i += 1;
    }
}

fn prune(
    src: Source<'_>,
    attrs: &[Attr],
    nodes: &mut [Node],
    facts: &[Fact],
    signals: &Signals,
    all: bool,
) -> Result<(i32, usize, bool)> {
    #[cfg(rc_has_native_kernels)]
    if super::native_active() {
        let (mut root, mut whole) = (0, 0);
        // SAFETY: The fact array has one entry per node. Neither slice is retained.
        let kind = unsafe {
            native::rc_dom_distill(
                src.html.as_ptr(),
                src.decoded.as_ptr(),
                src.html.len(),
                attrs.as_ptr(),
                nodes.as_mut_ptr(),
                nodes.len(),
                facts.as_ptr(),
                signals,
                i32::from(all),
                &mut root,
                &mut whole,
            )
        };
        if kind < 0 {
            return Err("distillation allocation failed");
        }
        return Ok((kind, root as usize, whole != 0));
    }
    Ok(fallback::dom::distill(
        src, attrs, nodes, facts, signals, all,
    ))
}

/// Extracts the main content and page metadata without running page scripts.
pub fn distill_html(html: &str, opts: &DistillOpts) -> Result<DistilledHtml> {
    tree(html, |s, n, attrs| {
        let (mut facts, sig, mut parsed) = survey(s, n, attrs, &opts.url, opts.skip_links);
        mark_context(s, n, attrs, &mut facts, &parsed);
        let (kind, root, is_whole) = prune(s, attrs, n, &facts, &sig, opts.keep_all)?;
        if !opts.keep_all && kind == 3 {
            focus_posts(n, &facts, root);
            for i in n[root].range(root) {
                if facts[i].flags & F_QUOTE != 0
                    && (n[i].attr(s, attrs, "data-author").is_some()
                        || n[i].attr(s, attrs, "data-ipsquote-username").is_some()
                        || n[i].attr(s, attrs, "data-source").is_some()
                        || n[i + 1..n[i].end as usize]
                            .iter()
                            .take(4)
                            .any(|x| x.tag_id == TAG_CITE))
                {
                    n[i].drop = 1;
                }
            }
        }
        if !opts.keep_all
            && kind == 3
            && sig.hints & 128 != 0
            && sig.articles == 0
            && sig.hints & 256 == 0
        {
            let mut bodies = n[root]
                .range(root)
                .filter(|&i| facts[i].flags & (F_BODY | F_MAIN) == F_BODY && n[i].drop == 0);
            if let Some(body) = bodies.next()
                && bodies.next().is_none()
                && n[body]
                    .range(body)
                    .map(|i| facts[i].weight as u64)
                    .sum::<u64>()
                    >= 300
            {
                for i in n[body].end as usize..n[root].end as usize {
                    if n[i].bits & V_COMMENTS != 0 {
                        n[i].drop = 1;
                    }
                }
            }
        }
        if !opts.keep_all && matches!(kind, 2..=6) {
            prune_controls(s, n, attrs, &facts, root, kind);
        }
        let page_type = match kind {
            0 => PageType::Article,
            1 => PageType::Documentation,
            2 => PageType::Service,
            3 => PageType::Forum,
            4 => PageType::Collection,
            5 => PageType::Listing,
            6 => PageType::Product,
            _ => return Err("invalid page type"),
        };
        let keep = opts.keep_title || opts.keep_all || sig.path == -2 || !matches!(kind, 0 | 3);
        let resolved;
        let base = if parsed.base_href.is_empty() {
            opts.url.as_str()
        } else {
            resolved = render::resolve(&opts.url, &parsed.base_href);
            &resolved
        };
        let mut writer = render::Writer::new(s, n, attrs, base, opts.plain_text, opts.max_bytes);
        if !opts.keep_all && sig.own + sig.linked >= 80 {
            writer.filter_images = n[root]
                .range(root)
                .filter(|&i| facts[i].flags & F_MEDIA != 0 && n[i].tag_id == TAG_IMG)
                .take(4)
                .count()
                >= 4;
        }
        writer.dedup_sections = !opts.keep_all;
        let mut h1 = None;
        let mut i = 1;
        while i < n.len() {
            if n[i].drop != 0 {
                i = n[i].end as usize;
                continue;
            }
            if facts[i].flags & F_H1 != 0 && i + 1 < n[i].end as usize {
                h1 = Some(i);
                if n[root].range(root).contains(&i) {
                    break;
                }
            }
            i += 1;
        }
        if let Some(i) = h1 {
            let title = writer.flat(i, false);
            if kind == 6 && !opts.keep_all && title.len() >= 12 {
                writer.product_title = Some(title.clone());
            }
            if parsed.title.is_empty() {
                parsed.title = title.clone()
            }
            if keep
                && !n[root].range(root).contains(&i)
                && !(n[root].range(root).any(|j| facts[j].flags & F_H1 != 0))
            {
                writer.write(i, None);
            } else if !keep
                && !title.is_empty()
                && parsed.title.to_lowercase().contains(&title.to_lowercase())
            {
                writer.skip = Some(i);
            }
        }
        writer.write(root, Some(&facts));
        if kind == 6
            && !opts.keep_all
            && writer.weight < 350
            && !writer.truncated
            && let Some(description) = metadata::product_description(&parsed)
            && description.len() >= 120
            && description
                .split(|ch: char| !ch.is_alphanumeric())
                .filter(|w| w.len() >= 5)
                .take(8)
                .filter(|word| writer.out.contains(word))
                .nth(3)
                .is_none()
        {
            writer.paragraph(&description);
        }
        let summary_only = writer.weight == 0
            && !opts.keep_all
            && !writer.truncated
            && matches!(kind, 4 | 5)
            && parsed.description.len() >= 80
            && parsed
                .title
                .split(['|', '–', '—'])
                .next()
                .is_some_and(|title| {
                    let title = title.trim();
                    title.len() >= 8
                        && parsed
                            .description
                            .get(..title.len())
                            .is_some_and(|start| start.eq_ignore_ascii_case(title))
                });
        if summary_only {
            writer.paragraph(&parsed.description);
        }
        writer.finish();
        let total_words = writer.words + writer.repeated;
        let is_remnant = total_words < 150
            && (n[root].bits & V_COVER != 0
                || total_words < 40
                    && n.iter()
                        .enumerate()
                        .filter(|(i, x)| x.kind == 1 && facts[*i].flags & F_IGNORE == 0)
                        .map(|(_, x)| word_count_with(x.data.bytes(s), writer.native))
                        .sum::<usize>()
                        >= 300);
        let blocked = writer.weight < 1500
            && std::iter::once(parsed.title.as_str())
                .chain(writer.out.lines())
                .any(|line| {
                    let text = line
                        .trim_start_matches(['#', ' ', '>', '*', '['])
                        .to_ascii_lowercase();
                    [
                        "access denied",
                        "attention required!",
                        "just a moment",
                        "verify you are human",
                        "verify you are a human",
                        "checking your browser",
                        "please enable cookies",
                        "security verification",
                        "captcha",
                        "403 forbidden",
                        "アクセスが拒否",
                    ]
                    .iter()
                    .any(|phrase| text.starts_with(phrase))
                });
        let defect = if blocked {
            DistillDefect::Blocked
        } else if writer.weight == 0 {
            DistillDefect::Empty
        } else if summary_only
            || writer.weight < 40
            || writer.weight < 200
                && !is_whole
                && parsed.script_count > 0
                && html.len() > 8 * writer.weight
                && writer.headings < 2
        {
            DistillDefect::Thin
        } else {
            DistillDefect::None
        };
        parsed.truncated = writer.truncated;
        parsed.markdown = writer.out;
        Ok(DistilledHtml {
            parsed,
            page_type,
            defect,
            visible_chars: writer.chars,
            visible_weight: writer.weight,
            heading_count: writer.headings,
            repeated_words: writer.repeated,
            is_remnant,
            is_whole,
        })
    })
}

/// Renders outermost CSS matches in document order. Returns None for no match.
pub fn select_html(
    html: &str,
    selector: &str,
    url: &str,
    plain_text: bool,
    max_bytes: usize,
) -> Result<Option<String>> {
    tree(html, |s, n, attrs| {
        selector::select(s, n, attrs, selector)?;
        let base = resolve_base(s, n, attrs, url);
        let mut w = render::Writer::new(s, n, attrs, &base, plain_text, max_bytes);
        let mut found = false;
        let mut i = 1;
        while i < n.len() {
            if n[i].selected == 0 {
                i += 1;
                continue;
            }
            found = true;
            w.write(i, None);
            i = n[i].end as usize;
        }
        w.finish();
        Ok(found.then_some(w.out))
    })
}
fn resolve_base(s: Source<'_>, n: &[Node], attrs: &[Attr], url: &str) -> String {
    let base = n
        .iter()
        .find(|x| x.tag_id == TAG_BASE)
        .and_then(|x| x.attr(s, attrs, "href"))
        .unwrap_or("");
    render::resolve(url, base)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_content_replaces_the_short_body_decision() {
        let opts = DistillOpts {
            url: "https://example.org/services".into(),
            ..Default::default()
        };
        let intro = "x".repeat(100);
        let short = format!("<div itemprop='articleBody'>{intro}</div>");
        assert!(distill_html(&short, &opts).unwrap().is_whole);
        let extra = "y".repeat(600);
        let html = format!("<div itemprop='articleBody'>{intro}<noscript>{extra}</noscript></div>");
        let doc = distill_html(&html, &opts).unwrap();
        assert!(doc.parsed.markdown.contains(&extra));
        assert!(!doc.is_whole);
    }
}
