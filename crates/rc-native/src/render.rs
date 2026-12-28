use super::super::{native_active, weigh_utf8_with, word_count_with, xxh64_with};
use super::{Attr, Fact, Node, Source, table::*};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

#[derive(Default)]
struct IdentityHasher(u64);

impl Hasher for IdentityHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, _: &[u8]) {
        unreachable!()
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = i;
    }
    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.0 = self.0.wrapping_add(i as u64);
    }
}

type FastHashSet<T> = HashSet<T, BuildHasherDefault<IdentityHasher>>;
type FastHashMap<K, V> = HashMap<K, V, BuildHasherDefault<IdentityHasher>>;

// 64 list levels of prebuilt indent; deeper nesting falls back to `repeat`.
const LIST_INDENT: &str = "                                                                                                                                ";

// Byte fold equal to split_whitespace().join(" ") for ASCII-only input (folds \v too).
#[inline]
fn fold_ws(b: u8) -> bool {
    b == b' ' || b.wrapping_sub(9) <= 4
}

// Chunks keep inner lone spaces; runs of whitespace join chunks with one space.
#[inline]
fn chunk_end(b: &[u8], start: usize) -> usize {
    let mut end = start;
    while end < b.len() {
        if fold_ws(b[end]) && !(b[end] == b' ' && end + 1 < b.len() && !fold_ws(b[end + 1])) {
            break;
        }
        end += 1;
    }
    end
}

fn fold_ascii_words(dst: &mut String, src: &str) {
    let b = src.as_bytes();
    let mut i = 0;
    while i < b.len() && fold_ws(b[i]) {
        i += 1;
    }
    while i < b.len() {
        let end = chunk_end(b, i);
        if !dst.is_empty() {
            dst.push(' ');
        }
        dst.push_str(&src[i..end]);
        i = end;
        while i < b.len() && fold_ws(b[i]) {
            i += 1;
        }
    }
}

// One pass over a byte run: None = already folded, Some(1) = fold over ASCII
// bytes, Some(2) = fold with Unicode whitespace (non-ASCII or \v present).
#[inline]
fn fold_kind(b: &[u8]) -> Option<u8> {
    let classify = || {
        for &c in b {
            if c >= 128 || c == 0x0b {
                return Some(2);
            }
        }
        Some(1)
    };
    if b.first() == Some(&b' ') {
        return classify();
    }
    let mut prev_space = false;
    for &c in b {
        if !(32..128).contains(&c) || (c == b' ' && prev_space) {
            return classify();
        }
        prev_space = c == b' ';
    }
    if prev_space {
        return classify();
    }
    None
}

// Kind of an already-dirty run: 1 = fold over ASCII bytes, 2 = fold with
// Unicode whitespace, 3 = keep as-is (lone \v or exotic control, no fold dirt).
fn dirty_kind(b: &[u8]) -> u8 {
    let mut fold = false;
    let mut vt = false;
    let mut prev_space = false;
    for &c in b {
        if c >= 128 {
            return 2;
        }
        if c == 0x0b {
            vt = true;
        } else if matches!(c, b'\n' | b'\t' | b'\r' | 0x0c) || (c == b' ' && prev_space) {
            fold = true;
        }
        prev_space = c == b' ';
    }
    match (fold, vt) {
        (true, false) => 1,
        (true, true) => 2,
        // Lone \v or exotic control: the old trim_end path keeps them verbatim.
        _ => 3,
    }
}

pub(super) fn safe_url(url: &str) -> bool {
    if url.is_empty() {
        return false;
    }
    let mut non_ascii = false;
    for &b in url.as_bytes() {
        if b < 32 || b == 127 {
            return false;
        }
        non_ascii |= b >= 128;
    }
    if non_ascii && url.chars().any(char::is_control) {
        return false;
    }
    if url.starts_with("https://") || url.starts_with("http://") {
        return true;
    }
    if let Some((scheme, _)) = url.split_once(':')
        && !scheme.contains(['/', '?', '#'])
    {
        return ["http", "https", "mailto", "tel", "ftp"]
            .iter()
            .any(|s| scheme.eq_ignore_ascii_case(s));
    }
    true
}
pub(super) fn resolve(base: &str, url: &str) -> String {
    let url = url.trim();
    if url.is_empty() {
        return base.to_owned();
    }
    if !safe_url(url) {
        return String::new();
    }
    if url.starts_with("https://") || url.starts_with("http://") {
        return url.to_owned();
    }
    let Some((scheme, hostpath)) = base.split_once("://") else {
        return url.to_owned();
    };
    if !matches!(scheme, "http" | "https") {
        return url.to_owned();
    }
    if url.starts_with("//") {
        return format!("{scheme}:{url}");
    }
    if url.starts_with('#') {
        return format!("{}{url}", base.split('#').next().unwrap_or(""));
    }
    if url.starts_with('?') {
        return format!("{}{url}", base.split(['?', '#']).next().unwrap_or(""));
    }
    if url
        .split(['?', '#', '/'])
        .next()
        .is_some_and(|s| s.contains(':'))
    {
        return url.to_owned();
    }
    let site = hostpath.split(['?', '#']).next().unwrap_or("");
    let (host, path) = site.split_once('/').unwrap_or((site, ""));
    let dir = path.rsplit_once('/').map_or("", |(d, _)| d);
    let (path, suffix) = url.split_at(url.find(['?', '#']).unwrap_or(url.len()));
    if (path.starts_with('/') || dir.is_empty())
        && !path.contains("//")
        && !path.split('/').any(|s| matches!(s, "." | ".."))
    {
        let mut result = String::with_capacity(scheme.len() + host.len() + url.len() + 4);
        result.push_str(scheme);
        result.push_str("://");
        result.push_str(host);
        if !path.starts_with('/') {
            result.push('/');
        }
        result.push_str(url);
        return result;
    }
    let mut segments = Vec::new();
    if !path.starts_with('/') && !dir.is_empty() {
        segments.extend(dir.split('/'))
    }
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            _ => segments.push(seg),
        }
    }
    let mut result = format!("{scheme}://{host}/{}", segments.join("/"));
    if path.ends_with('/') && !result.ends_with('/') {
        result.push('/')
    }
    result.push_str(suffix);
    result
}

pub(super) struct Writer<'a> {
    s: Source<'a>,
    n: &'a [Node],
    attrs: &'a [Attr],
    base: &'a str,
    plain: bool,
    pub native: bool,
    limit: usize,
    pub out: String,
    pub chars: usize,
    pub weight: usize,
    pub headings: usize,
    pub repeated: usize,
    pub words: usize,
    pub truncated: bool,
    pub skip: Option<usize>,
    pub filter_images: bool,
    pub dedup_sections: bool,
    pub product_title: Option<String>,
    pending: usize,
    space: bool,
    quotes: usize,
    link: Option<usize>,
    lists: Vec<usize>,
    seen: FastHashSet<(u64, usize)>,
    scratch: String,
    scratch_raw: String,
}
impl<'a> Writer<'a> {
    pub fn new(
        s: Source<'a>,
        n: &'a [Node],
        attrs: &'a [Attr],
        base: &'a str,
        plain: bool,
        max: usize,
    ) -> Self {
        let limit = if max == 0 { 4 * 1024 * 1024 } else { max };
        // Output tracks kept text bytes; sizing once avoids growth memcpys on
        // large pages, while small pages keep the cheap source-based estimate.
        let cap = if s.html.len() >= 64 * 1024 {
            n.iter()
                .filter(|x| x.kind == 1 || x.kind == 2)
                .map(|x| x.data.len as usize)
                .sum::<usize>()
                .min(limit)
        } else {
            (s.html.len() / 8).clamp(1024, 65536).min(limit)
        };
        Self {
            s,
            n,
            attrs,
            base,
            plain,
            native: native_active(),
            limit,
            out: String::with_capacity(cap.max(1024)),
            chars: 0,
            weight: 0,
            headings: 0,
            repeated: 0,
            words: 0,
            truncated: false,
            skip: None,
            filter_images: false,
            dedup_sections: false,
            product_title: None,
            pending: 0,
            space: false,
            quotes: 0,
            link: None,
            lists: vec![],
            seen: FastHashSet::default(),
            scratch: String::with_capacity(1024),
            scratch_raw: String::with_capacity(1024),
        }
    }
    fn attr(&self, i: usize, key: &str) -> &'a str {
        self.n[i].attr(self.s, self.attrs, key).unwrap_or("")
    }
    fn tag(&self, i: usize) -> u8 {
        self.n[i].tag_id
    }
    fn put(&mut self, v: &str) {
        if self.truncated {
            return;
        }
        let mut len = v.len().min(self.limit - self.out.len());
        if len < v.len() {
            self.truncated = true;
            while !v.is_char_boundary(len) {
                len -= 1
            }
        }
        self.out.push_str(&v[..len]);
    }
    fn br(&mut self, count: usize) {
        if self.link.is_some() {
            self.space = !self.out.ends_with('[');
            return;
        }
        self.pending = self.pending.max(count);
        self.space = false;
    }
    fn flush(&mut self) {
        if (self.pending > 0 || self.out.is_empty()) && !self.plain && self.quotes > 0 {
            if !self.out.is_empty() {
                self.put("\n")
            }
            for _ in 0..self.quotes.min(self.limit / 2 + 1) {
                self.put("> ");
                if self.truncated {
                    break;
                }
            }
        } else if !self.out.is_empty() {
            if self.pending > 0 {
                self.put(if self.pending >= 2 { "\n\n" } else { "\n" })
            } else if self.space && !self.out.ends_with([' ', '\n']) {
                self.put(" ")
            }
        }
        self.space = false;
        self.pending = 0;
    }
    fn mark(&mut self, v: &str) {
        if !self.plain {
            self.flush();
            self.put(v);
        }
    }
    fn visible(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.flush();
        let start = self.out.len();
        self.put(text);
        self.measure(start);
    }
    fn measure(&mut self, start: usize) {
        let bytes = &self.out.as_bytes()[start..];
        if bytes.len() < 64 {
            let (weight, chars, words) = super::fallback::visible_metrics(bytes);
            self.weight += weight;
            self.chars += chars;
            self.words += words;
            return;
        }
        let (w, c) = weigh_utf8_with(bytes, self.native);
        self.chars += c;
        self.weight += w;
        self.words += word_count_with(bytes, self.native);
    }
    fn text(&mut self, raw: &str) {
        let bytes = raw.as_bytes();
        if bytes.is_empty() {
            return;
        }
        let raw = if bytes[0] >= 128 {
            if raw.starts_with(char::is_whitespace) {
                self.space = true;
                raw.trim_start()
            } else {
                raw
            }
        } else if super::is_ascii_ws(bytes[0]) {
            self.space = true;
            super::trim_start_fast(raw)
        } else {
            raw
        };
        if raw.is_empty() {
            return;
        }
        self.flush();
        let start = self.out.len();
        let b = raw.as_bytes();
        let mut clean = true;
        let mut prev_space = false;
        let mut non_ws = 0usize;
        let mut words = 0usize;
        let mut prev_alnum = false;
        for &c in b {
            if !(32..128).contains(&c) || (c == b' ' && prev_space) {
                clean = false;
                break;
            }
            prev_space = c == b' ';
            non_ws += usize::from(c != b' ');
            let alnum = c.is_ascii_alphanumeric();
            words += usize::from(alnum && !prev_alnum);
            prev_alnum = alnum;
        }
        if clean {
            let end_ws = b[b.len() - 1] == b' ';
            let out_slice = if end_ws { &raw[..raw.len() - 1] } else { raw };
            self.put(out_slice);
            self.space = end_ws;
            if !self.truncated {
                self.weight += non_ws;
                self.chars += non_ws;
                self.words += words;
                return;
            }
        } else {
            match dirty_kind(b) {
                1 => {
                    // Fold chunk-wise straight into out; skips a scratch copy.
                    let mut i = 0;
                    while i < b.len() && fold_ws(b[i]) {
                        i += 1;
                    }
                    let mut first = true;
                    while i < b.len() {
                        let end = chunk_end(b, i);
                        if !first {
                            self.put(" ");
                        }
                        self.put(&raw[i..end]);
                        first = false;
                        if self.truncated {
                            break;
                        }
                        i = end;
                        while i < b.len() && fold_ws(b[i]) {
                            i += 1;
                        }
                    }
                }
                2 => {
                    for (i, word) in raw.split_whitespace().enumerate() {
                        if i != 0 {
                            self.put(" ")
                        }
                        self.put(word);
                        if self.truncated {
                            break;
                        }
                    }
                }
                // Lone \v or exotic control: kept byte-for-byte as before.
                _ => self.put(super::trim_end_fast(raw)),
            }
            let last = b[b.len() - 1];
            self.space = if last < 128 {
                super::is_ascii_ws(last)
            } else {
                raw.ends_with(char::is_whitespace)
            };
        }
        self.measure(start);
    }
    fn flat_into(&mut self, root: usize) {
        self.scratch_raw.clear();
        let mut i = root + 1;
        while i < self.n[root].end as usize {
            let node = self.n[i];
            if node.drop != 0
                || matches!(node.tag_id, TAG_STYLE | TAG_SVG | TAG_TEMPLATE | TAG_SCRIPT)
            {
                i = node.end as usize;
                continue;
            }
            if matches!(node.kind, 1 | 2) {
                self.scratch_raw.push_str(node.data.get(self.s));
            } else if self.tag(i) == TAG_BR {
                self.scratch_raw.push('\n');
            } else if matches!(self.tag(i), TAG_DIV | TAG_P | TAG_LI | TAG_TR | TAG_TD) {
                self.scratch_raw.push(' ');
            }
            i += 1;
        }
        let b = self.scratch_raw.as_bytes();
        match fold_kind(b) {
            None => std::mem::swap(&mut self.scratch, &mut self.scratch_raw),
            Some(1) => {
                self.scratch.clear();
                fold_ascii_words(&mut self.scratch, &self.scratch_raw);
            }
            Some(_) => {
                self.scratch.clear();
                for word in self.scratch_raw.split_whitespace() {
                    if !self.scratch.is_empty() {
                        self.scratch.push(' ');
                    }
                    self.scratch.push_str(word);
                }
            }
        }
    }
    pub fn flat(&self, root: usize, raw: bool) -> String {
        let mut text = String::new();
        let mut i = root + 1;
        while i < self.n[root].end as usize {
            let node = self.n[i];
            if node.drop != 0
                || raw && node.bits & V_GUTTER != 0
                || matches!(node.tag_id, TAG_STYLE | TAG_SVG | TAG_TEMPLATE | TAG_SCRIPT)
            {
                i = node.end as usize;
                continue;
            }
            if matches!(node.kind, 1 | 2) {
                text.push_str(node.data.get(self.s))
            } else if self.tag(i) == TAG_BR {
                text.push('\n')
            } else if !raw && matches!(self.tag(i), TAG_DIV | TAG_P | TAG_LI | TAG_TR | TAG_TD) {
                text.push(' ')
            }
            i += 1;
        }
        if raw {
            text
        } else {
            match fold_kind(text.as_bytes()) {
                None => text,
                Some(1) => {
                    let mut flat = String::with_capacity(text.len());
                    fold_ascii_words(&mut flat, &text);
                    flat
                }
                Some(_) => {
                    let mut flat = String::with_capacity(text.len());
                    for word in text.split_whitespace() {
                        if !flat.is_empty() {
                            flat.push(' ');
                        }
                        flat.push_str(word);
                    }
                    flat
                }
            }
        }
    }
    fn code(&mut self, i: usize, block: bool) {
        let mut child = i + 1;
        if block
            && child < self.n[i].end as usize
            && self.tag(child) == TAG_CODE
            && self.n[child].drop == 0
            && self.n[child].end == self.n[i].end
            && self.n[child].bits & V_GUTTER == 0
        {
            child += 1;
        }
        let code = if self.n[i].end as usize == child + 1
            && self.n[child].kind == 1
            && self.n[child].drop == 0
        {
            Cow::Borrowed(self.n[child].data.get(self.s))
        } else {
            Cow::Owned(self.flat(i, true))
        };
        let text = code.trim_matches(['\r', '\n']);
        if text.is_empty() {
            return;
        }
        if self.plain {
            if block {
                self.br(2);
            }
            self.visible(text);
            if block {
                self.br(2);
            }
            return;
        }
        let fence = if !text.contains('`') {
            Cow::Borrowed(if block { "```" } else { "`" })
        } else {
            let ticks = text.split(|c| c != '`').map(str::len).max().unwrap_or(0) + 1;
            Cow::Owned("`".repeat(ticks.max(if block { 3 } else { 1 })))
        };
        if block {
            self.br(2);
            let language = (i..self.n[i].end as usize)
                .chain([self.n[i].parent as usize])
                .find_map(|j| {
                    for key in ["data-language", "data-lang", "lang"] {
                        let lang = self.attr(j, key);
                        if !lang.is_empty()
                            && !(key == "lang"
                                && lang.len() == 2
                                && !matches!(lang, "go" | "js" | "ts" | "rs" | "sh" | "py"))
                        {
                            return Some(lang);
                        }
                    }
                    let mut classes = self.attr(j, "class").split_ascii_whitespace();
                    while let Some(cl) = classes.next() {
                        if let Some(v) = cl
                            .strip_prefix("language-")
                            .or_else(|| cl.strip_prefix("lang-"))
                        {
                            return Some(v);
                        }
                        if matches!(cl, "hljs" | "highlight" | "sourceCode") {
                            return classes.find(|v| {
                                !matches!(*v, "copy" | "gutter" | "linenos" | "highlight")
                            });
                        }
                    }
                    None
                })
                .filter(|lang| {
                    lang.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_+-#".contains(&b))
                })
                .unwrap_or("");
            self.mark(&fence);
            if !self.plain {
                self.put(language);
                self.put("\n")
            }
            self.visible(text);
            if !self.plain {
                self.put("\n");
                self.put(&fence)
            }
            self.br(2);
        } else {
            self.mark(&fence);
            self.visible(text);
            if !self.plain {
                self.put(&fence)
            }
        }
    }
    fn math(&mut self, i: usize) {
        let tex = (i + 1..self.n[i].end as usize).find(|&j| {
            self.tag(j) == TAG_ANNOTATION
                && self
                    .attr(j, "encoding")
                    .to_ascii_lowercase()
                    .contains("tex")
        });
        let alt = self.attr(i, "alttext");
        let formula = if !alt.is_empty() {
            alt.to_owned()
        } else {
            self.flat(tex.unwrap_or(i), true)
        };
        let mut display =
            self.attr(i, "type").contains("display") || self.attr(i, "display") == "block";
        let mut parent = self.n[i].parent as usize;
        for _ in 0..4 {
            if parent == 0 {
                break;
            }
            display |= self
                .attr(parent, "class")
                .split_ascii_whitespace()
                .any(|c| c == "katex-display");
            parent = self.n[parent].parent as usize;
        }
        let fence = if display { "$$" } else { "$" };
        if display {
            self.br(2)
        }
        self.mark(fence);
        if display && !self.plain {
            self.put("\n")
        }
        self.visible(formula.trim());
        if !self.plain {
            if display {
                self.put("\n")
            }
            self.put(fence)
        }
        if display {
            self.br(2)
        }
    }
    fn table(&mut self, root: usize) -> bool {
        if self.plain || matches!(self.attr(root, "role"), "presentation" | "none") {
            return false;
        }
        let mut rows = Vec::<Vec<Cow<'a, str>>>::new();
        let mut header = false;
        let mut cells = 0;
        let mut bytes = 0;
        let mut i = root + 1;
        while i < self.n[root].end as usize {
            if self.n[i].drop != 0 {
                i = self.n[i].end as usize;
                continue;
            }
            match self.tag(i) {
                TAG_TABLE | TAG_PRE => return false,
                TAG_TR => {
                    if rows.len() >= 1024 {
                        return false;
                    }
                    rows.push(vec![])
                }
                TAG_TH | TAG_TD => {
                    let Some(row) = rows.last_mut() else {
                        return false;
                    };
                    if row.len() >= 64
                        || cells >= 4096
                        || self.attr(i, "colspan").parse::<usize>().unwrap_or(1) > 1
                    {
                        return false;
                    }
                    if (i + 1..self.n[i].end as usize)
                        .any(|j| matches!(self.tag(j), TAG_TABLE | TAG_PRE | TAG_UL | TAG_OL))
                    {
                        return false;
                    }
                    header |= self.tag(i) == TAG_TH;
                    let text = if self.n[i].end as usize == i + 2
                        && self.n[i + 1].kind == 1
                        && self.n[i + 1].drop == 0
                        && let value = super::trim_fast(self.n[i + 1].data.get(self.s))
                        && !value.contains(char::is_whitespace)
                    {
                        Cow::Borrowed(value)
                    } else {
                        Cow::Owned(self.flat(i, false))
                    };
                    bytes += text.len();
                    if bytes > 256 * 1024 {
                        return false;
                    }
                    row.push(text);
                    cells += 1;
                    i = self.n[i].end as usize;
                    continue;
                }
                _ => {}
            }
            i += 1;
        }
        let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
        if columns < 2 || rows.len() < 2 || !header && rows.iter().any(|r| r.len() != columns) {
            return false;
        }
        let slots: Vec<_> = (0..columns)
            .filter(|&j| j == 0 || rows.iter().any(|r| r.get(j) != r.get(j - 1)))
            .collect();
        self.br(2);
        for (index, row) in rows.iter().enumerate() {
            self.mark("|");
            for &column in &slots {
                self.put(" ");
                if let Some(value) = row.get(column) {
                    if value.contains('|') {
                        self.visible(&value.replace('|', "\\|"))
                    } else {
                        self.visible(value)
                    }
                }
                self.put(" |");
            }
            self.br(1);
            if index == 0 {
                self.mark("|");
                for _ in &slots {
                    self.put(" --- |")
                }
                self.br(1)
            }
        }
        self.br(2);
        true
    }
    fn destination(&mut self, href: &str) {
        let resolved;
        let url = if href.starts_with("https://") || href.starts_with("http://") {
            href.trim()
        } else {
            resolved = resolve(self.base, href);
            &resolved
        };
        self.put("](");
        let mut start = 0;
        for (i, b) in url.bytes().enumerate() {
            let escape = match b {
                b' ' => "%20",
                b'(' => "%28",
                b')' => "%29",
                _ => continue,
            };
            self.put(&url[start..i]);
            self.put(escape);
            start = i + 1;
        }
        self.put(&url[start..]);
        self.put(")");
    }
    fn close(&mut self, i: usize) {
        match self.tag(i) {
            TAG_UL | TAG_OL => {
                self.lists.pop();
                self.br(if self.lists.is_empty() { 2 } else { 1 })
            }
            TAG_LI | TAG_DT | TAG_DD | TAG_TR => self.br(1),
            TAG_TD | TAG_TH => self.space = true,
            TAG_BLOCKQUOTE => {
                self.quotes -= 1;
                self.br(2);
            }
            TAG_A if self.link == Some(i) => {
                self.link = None;
                self.destination(self.attr(i, "href"))
            }
            TAG_STRONG | TAG_B if !self.plain => self.put("**"),
            TAG_EM | TAG_I if !self.plain => self.put("*"),
            TAG_S | TAG_DEL if !self.plain => self.put("~~"),
            TAG_H1 | TAG_H2 | TAG_H3 | TAG_H4 | TAG_H5 | TAG_H6 | TAG_P | TAG_SECTION
            | TAG_ARTICLE | TAG_TABLE | TAG_FIGURE | TAG_FIGCAPTION => self.br(2),
            TAG_DIV | TAG_MAIN | TAG_ASIDE | TAG_HEADER | TAG_FOOTER => self.br(1),
            _ => {}
        }
    }
    pub fn write(&mut self, root: usize, facts: Option<&[Fact]>) {
        self.br(2);
        let mut stack = Vec::<usize>::new();
        let mut i = root;
        let mut dedup_end = 0;
        let mut sections: FastHashMap<(u64, usize), usize> = FastHashMap::default();
        let mut section: Option<(usize, (u64, usize), usize)> = None;
        let end = self.n[root].end as usize;
        while i < end && !self.truncated {
            while stack.last().is_some_and(|&j| self.n[j].end as usize <= i) {
                self.close(stack.pop().unwrap())
            }
            if let Some((stop, key, words)) = section
                && i >= stop
            {
                sections.insert(key, self.words + self.repeated - words);
                section = None;
            }
            let node = self.n[i];
            let tag = self.tag(i);
            if node.drop != 0 || Some(i) == self.skip {
                i = node.end as usize;
                continue;
            }
            let math_script = tag == TAG_SCRIPT
                && self
                    .attr(i, "type")
                    .get(..8)
                    .is_some_and(|x| x.eq_ignore_ascii_case("math/tex"));
            if node.kind == 3
                || matches!(
                    tag,
                    TAG_STYLE | TAG_TEMPLATE | TAG_SVG | TAG_IFRAME | TAG_HEAD
                )
                || tag == TAG_SCRIPT && !math_script
            {
                i = node.end as usize;
                continue;
            }
            if node.kind != 0 {
                let mut text = node.data.get(self.s);
                if self.link.is_some()
                    && let Some(label) = text.strip_prefix('[').and_then(|v| v.strip_suffix(']'))
                    && !label.is_empty()
                {
                    text = label;
                }
                if facts.is_some()
                    && self.pending == 0
                    && !self.space
                    && text
                        .as_bytes()
                        .first()
                        .is_some_and(u8::is_ascii_alphanumeric)
                    && self
                        .out
                        .as_bytes()
                        .last()
                        .is_some_and(u8::is_ascii_alphanumeric)
                    && matches!(
                        self.tag(node.parent as usize),
                        TAG_SPAN | TAG_A | TAG_TIME | TAG_LABEL
                    )
                {
                    self.space = true;
                }
                self.text(text);
                i += 1;
                continue;
            }
            // Disjoint source ranges bound hashing even for deeply nested sections.
            if self.dedup_sections
                && section.is_none()
                && i != root
                && node.rank > node.data.off.saturating_add(128)
                && (tag == TAG_ARTICLE
                    || tag == TAG_DIV && node.bits & V_PRODUCT != 0 && node.end as usize - i < 128)
                && let Some(raw) = self.s.html.get(node.data.off as usize..node.rank as usize)
            {
                let key = if tag == TAG_DIV {
                    raw.split_once('>').map_or(raw, |(_, body)| body.trim())
                } else {
                    raw
                };
                if key.len() >= 128 {
                    let skey = (xxh64_with(key.as_bytes(), 0, self.native), key.len());
                    if let Some(&words) = sections.get(&skey) {
                        self.repeated += words;
                        i = node.end as usize;
                        continue;
                    }
                    section = Some((node.end as usize, skey, self.words + self.repeated));
                }
            }
            if facts.is_some()
                && i >= dedup_end
                && matches!(
                    tag,
                    TAG_P
                        | TAG_LI
                        | TAG_BLOCKQUOTE
                        | TAG_H1
                        | TAG_H2
                        | TAG_H3
                        | TAG_H4
                        | TAG_H5
                        | TAG_H6
                )
                && node.end as usize - i < 256
            {
                let single_text = node.end as usize == i + 2 && self.n[i + 1].kind == 1;
                let single_slice = if single_text {
                    super::trim_fast(self.n[i + 1].data.get(self.s))
                } else {
                    self.flat_into(i);
                    ""
                };
                let text_len = if single_text {
                    single_slice.len()
                } else {
                    self.scratch.len()
                };
                if text_len >= 32 {
                    dedup_end = node.end as usize;
                    let words = {
                        let text_bytes = if single_text {
                            single_slice.as_bytes()
                        } else {
                            self.scratch.as_bytes()
                        };
                        if text_bytes.len() < 64 {
                            super::fallback::word_count(text_bytes)
                        } else {
                            word_count_with(text_bytes, self.native)
                        }
                    };
                    let mut has_links = false;
                    for j in i + 1..node.end as usize {
                        if self.tag(j) == TAG_A {
                            if !has_links {
                                if single_text {
                                    self.scratch.clear();
                                    self.scratch.push_str(single_slice);
                                }
                                has_links = true;
                            }
                            self.scratch.push('\0');
                            self.scratch.push_str(self.attr(j, "href"));
                        }
                    }
                    let key_bytes = if has_links || !single_text {
                        self.scratch.as_bytes()
                    } else {
                        single_slice.as_bytes()
                    };
                    let h = xxh64_with(key_bytes, 0, self.native);
                    if !self.seen.insert((h, key_bytes.len())) {
                        self.repeated += words;
                        i = node.end as usize;
                        continue;
                    }
                }
            }
            match tag {
                TAG_TABLE if self.table(i) => {
                    i = node.end as usize;
                    continue;
                }
                TAG_SCRIPT | TAG_MATH => {
                    self.math(i);
                    i = node.end as usize;
                    continue;
                }
                TAG_PRE | TAG_CODE => {
                    self.code(i, tag == TAG_PRE);
                    i = node.end as usize;
                    continue;
                }
                TAG_BR => self.br(1),
                TAG_HR => {
                    self.br(2);
                    self.mark("---");
                    self.br(2)
                }
                TAG_P | TAG_SECTION | TAG_ARTICLE | TAG_TABLE | TAG_FIGURE | TAG_FIGCAPTION => {
                    if !matches!(self.tag(node.parent as usize), TAG_LI | TAG_BLOCKQUOTE) {
                        self.br(2)
                    }
                }
                TAG_DIV | TAG_MAIN | TAG_ASIDE | TAG_HEADER | TAG_FOOTER | TAG_TR | TAG_DT
                | TAG_DD => self.br(1),
                TAG_H1 | TAG_H2 | TAG_H3 | TAG_H4 | TAG_H5 | TAG_H6 if self.link.is_some() => {
                    self.headings += 1;
                }
                TAG_H1 | TAG_H2 | TAG_H3 | TAG_H4 | TAG_H5 | TAG_H6 => {
                    self.headings += 1;
                    self.br(2);
                    let level = (tag - TAG_H1 + 1) as usize;
                    self.mark(&"######"[..level]);
                    if !self.plain {
                        self.put(" ")
                    }
                }
                TAG_BLOCKQUOTE => {
                    self.br(2);
                    self.quotes += 1;
                }
                TAG_UL | TAG_OL => {
                    self.br(if self.lists.is_empty() { 2 } else { 1 });
                    self.lists.push(if tag == TAG_OL {
                        self.attr(i, "start").parse().unwrap_or(1)
                    } else {
                        0
                    })
                }
                TAG_LI => {
                    self.br(1);
                    if !self.plain {
                        self.flush();
                        let indent = self.lists.len().saturating_sub(1).min(self.limit / 2);
                        if indent <= 64 {
                            self.put(&LIST_INDENT[..indent * 2]);
                        } else {
                            self.put(&"  ".repeat(indent));
                        }
                        let number = self.lists.last().copied().unwrap_or(0);
                        if number == 0 {
                            self.put("- ")
                        } else {
                            self.scratch.clear();
                            let _ = std::fmt::Write::write_fmt(
                                &mut self.scratch,
                                format_args!("{number}. "),
                            );
                            let label = std::mem::take(&mut self.scratch);
                            self.put(&label);
                            self.scratch = label;
                            *self.lists.last_mut().unwrap() = number.saturating_add(1);
                        }
                    }
                }
                TAG_STRONG | TAG_B | TAG_EM | TAG_I | TAG_S | TAG_DEL
                    if node.end as usize == i + 1 =>
                {
                    i += 1;
                    continue;
                }
                TAG_STRONG | TAG_B => self.mark("**"),
                TAG_EM | TAG_I => self.mark("*"),
                TAG_S | TAG_DEL => self.mark("~~"),
                TAG_A if self.link.is_none() => {
                    if !self.plain
                        && self.out.ends_with(')')
                        && node.prev != 0
                        && self.tag(node.prev as usize) == TAG_A
                    {
                        self.space = true;
                    }
                    let end = node.end as usize;
                    if facts.is_some() && end - i <= 128 {
                        let mut child = i + 1;
                        let mut alt = "";
                        let mut has_text = false;
                        while child < end {
                            let x = self.n[child];
                            if x.drop != 0 {
                                child = x.end as usize;
                                continue;
                            }
                            if x.kind == 1 && !super::trim_fast(x.data.get(self.s)).is_empty() {
                                has_text = true;
                                break;
                            }
                            if alt.is_empty() && self.tag(child) == TAG_IMG {
                                alt = super::trim_fast(self.attr(child, "alt"))
                            }
                            child += 1;
                        }
                        if !has_text {
                            if !alt.is_empty()
                                && self.product_title.as_deref() != Some(alt)
                                && alt.len() <= 96
                                && (!self.filter_images
                                    || !self.n[end..].iter().take(24).any(|x| {
                                        x.kind == 1
                                            && super::trim_fast(x.data.get(self.s)).len() >= 4
                                    }))
                                && !self.n[end..].iter().take(14).any(|x| {
                                    x.kind == 1
                                        && super::trim_fast(x.data.get(self.s)).len() >= 8
                                        && (alt.contains(super::trim_fast(x.data.get(self.s)))
                                            || x.data.get(self.s).contains(alt))
                                })
                            {
                                if !self.plain {
                                    let href = self.attr(i, "href");
                                    if safe_url(href) {
                                        self.mark("[");
                                        self.visible(alt);
                                        self.destination(href);
                                    } else {
                                        self.text(alt);
                                    }
                                } else {
                                    self.text(alt);
                                }
                            }
                            i = end;
                            continue;
                        }
                    }
                    if !self.plain {
                        let href = self.attr(i, "href");
                        if safe_url(href) {
                            self.mark("[");
                            self.link = Some(i);
                        }
                    }
                }
                TAG_IMG => {
                    let alt = self.attr(i, "alt");
                    if let Some(f) = facts {
                        if alt.is_empty()
                            || self.product_title.as_deref() == Some(alt)
                            || f[i].flags & F_IN_LINK != 0
                        {
                            i = node.end as usize;
                            continue;
                        }
                        let src = if self.attr(i, "src").is_empty() {
                            self.attr(i, "data-src")
                        } else {
                            self.attr(i, "src")
                        };
                        if self.filter_images
                            && (alt.len() > 120
                                || self.n[i + 1..].iter().take(8).any(|x| {
                                    x.kind == 1
                                        && x.data.len >= 16
                                        && super::trim_fast(x.data.get(self.s)) == alt
                                })
                                || self.tag(node.parent as usize) != TAG_FIGURE
                                    && (self.tag(node.parent as usize) != TAG_P
                                        || src.contains("1x1.")
                                        || alt.len() > 160)
                                    && !alt.starts_with(|c: char| c as u32 >= 0x1f000))
                        {
                            i = node.end as usize;
                            continue;
                        }
                        if !self.plain && self.link.is_none() && safe_url(src) {
                            self.mark("![");
                            self.visible(alt);
                            self.destination(src)
                        } else if !self.plain || alt.len() <= 8 && alt.chars().count() <= 2 {
                            self.text(alt)
                        }
                    } else {
                        let src = if self.attr(i, "src").is_empty() {
                            self.attr(i, "data-src")
                        } else {
                            self.attr(i, "src")
                        };
                        if !self.plain && self.link.is_none() && safe_url(src) {
                            self.mark("![");
                            self.visible(alt);
                            self.destination(src)
                        } else {
                            self.text(alt)
                        }
                    }
                }
                _ => {}
            }
            stack.push(i);
            i += 1;
        }
        while let Some(index) = stack.pop() {
            self.close(index)
        }
    }
    pub fn paragraph(&mut self, text: &str) {
        self.br(2);
        self.text(text);
    }
    pub fn finish(&mut self) {
        self.out.truncate(self.out.trim_end().len());
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::{weigh_utf8, word_count};
    use super::*;

    #[test]
    fn visible_metrics_keep_per_span_word_boundaries() {
        for sample in ["a", "é—中　文🦀", "A-b _c.d", "αβ12", "a\t b\n"] {
            for n in 0..=65 {
                let text = sample.repeat(n);
                let mut writer = Writer::new("".into(), &[], &[], "", false, 0);
                writer.visible(&text);
                writer.visible(&text);
                let (weight, chars) = weigh_utf8(text.as_bytes());
                assert_eq!((writer.weight, writer.chars), (2 * weight, 2 * chars));
                assert_eq!(writer.words, 2 * word_count(text.as_bytes()));
            }
        }
    }
}
