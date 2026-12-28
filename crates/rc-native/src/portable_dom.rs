use super::{name_end, raw_close, scan_attrs, skip_nested};
use crate::dom::{Attr, Fact, Node, Signals, Source, Span, table::*};

fn word(w: &str) -> u64 {
    let key = w.to_ascii_lowercase();
    WORDS
        .binary_search_by_key(&key.as_str(), |&(k, _)| k)
        .map_or(0, |i| WORDS[i].1)
}
fn vocabulary(v: &str) -> u64 {
    let mut bits = 0;
    let mut kind = false;
    for class in v.split_ascii_whitespace() {
        if UNSEEN_MARKS.contains(&class) {
            bits |= V_UNSEEN
        }
        if CART_MARKS.iter().any(|mark| class.contains(mark)) {
            bits |= V_CART
        }
        let qualified = class.split_once('-').is_some_and(|(w, _)| {
            matches!(
                w.to_ascii_lowercase().as_str(),
                "has" | "no" | "with" | "without" | "js" | "not" | "hide"
            )
        });
        let b = class.as_bytes();
        let mut i = 0;
        while i < b.len() {
            if !b[i].is_ascii_alphanumeric() {
                i += 1;
                continue;
            }
            let start = i;
            i += 1;
            while i < b.len()
                && b[i].is_ascii_alphanumeric()
                && !(b[i - 1].is_ascii_lowercase() && b[i].is_ascii_uppercase())
            {
                i += 1
            }
            let w = &class[start..i];
            for alpha in w
                .split(|c: char| c.is_ascii_digit())
                .filter(|s| !s.is_empty())
            {
                bits |= word(alpha)
                    & (V_NAMES_FORUM
                        | V_NAMES_THREAD
                        | V_POST
                        | V_POST_PART
                        | V_PRODUCT
                        | V_PRODUCT_PART
                        | V_MANUAL);
            }
            if qualified {
                continue;
            }
            bits |= word(w);
            let key = w.to_ascii_lowercase();
            if kind && matches!(key.as_str(), "body" | "content" | "text") {
                bits |= V_TEXT_BODY
            }
            kind = matches!(key.as_str(), "article" | "entry" | "post" | "story");
        }
    }
    bits
}
pub(crate) fn names(n: Node, s: Source<'_>, attrs: &[Attr]) -> u64 {
    n.attrs(attrs)
        .iter()
        .filter(|a| {
            ["class", "id"]
                .iter()
                .any(|k| a.key.get(s).eq_ignore_ascii_case(k))
        })
        .fold(0, |bits, a| bits | vocabulary(a.value.get(s)))
}

const RC_MAX_DOM_DEPTH: usize = 512;

pub(crate) fn parse(html: &str) -> (Vec<Node>, Vec<Attr>) {
    let src = html.as_bytes();
    let len = src.len();
    let mut n = Vec::with_capacity((len / 28).clamp(64, 16384));
    n.push(Node::default());
    let mut attrs = Vec::new();
    let mut stack: Vec<(usize, usize)> = Vec::with_capacity(64);
    let mut open_counts = [0u32; 128];
    let mut open_custom = 0u32;
    let mut paragraph = 0;
    let mut cdata_exhausted = false;
    let mut i = 0;
    let pop = |n: &mut Vec<Node>,
               stack: &mut Vec<(usize, usize)>,
               open_counts: &mut [u32; 128],
               open_custom: &mut u32| {
        let (idx, p) = stack.pop().unwrap();
        let tid = n[idx].tag_id as usize;
        if tid > 0 {
            open_counts[tid] -= 1;
        } else {
            *open_custom -= 1;
        }
        n[idx].end = n.len() as u32;
        p
    };
    while i < len {
        let start = i;
        let close = src[i..].starts_with(b"</");
        let ns = i + 1 + usize::from(close);
        if src[i] != b'<' || !src.get(ns).is_some_and(u8::is_ascii_alphabetic) {
            let (kind, data) =
                if src[i..].starts_with(b"<!--") || src[i..].starts_with(b"<![CDATA[") {
                    let comment = src[i + 2] == b'-';
                    i += if comment { 4 } else { 9 };
                    if !comment && cdata_exhausted {
                        continue;
                    }
                    let end = html[i..]
                        .find(if comment { "-->" } else { "]]>" })
                        .map_or(len, |x| i + x);
                    if !comment && end == len {
                        cdata_exhausted = true;
                        continue;
                    }
                    let data = Span::new(i, end);
                    i = (end + 3).min(len);
                    if comment && !matches!(data.get(html.into()), "$" | "/$" | "$?" | "$!") {
                        continue;
                    }
                    (if comment { 3 } else { 2 }, data)
                } else if src[i] == b'<' && matches!(src.get(i + 1), Some(b'!' | b'?')) {
                    i = html[i..].find('>').map_or(len, |x| i + x + 1);
                    continue;
                } else {
                    i = src[i + 1..]
                        .iter()
                        .position(|&b| b == b'<')
                        .map_or(len, |x| i + 1 + x);
                    (1, Span::new(start, i))
                };
            n.push(Node {
                data,
                kind,
                parent: stack.last().map_or(0, |x| x.0 as u32),
                end: n.len() as u32 + 1,
                ..Node::default()
            });
            continue;
        }
        let ne = name_end(src, ns);
        let raw_name = &src[ns..ne];
        let mut lower_buf = [0u8; 16];
        let owned_lower;
        let tag: &str = if raw_name.len() <= lower_buf.len() {
            for (dst, &b) in lower_buf.iter_mut().zip(raw_name.iter()) {
                *dst = b.to_ascii_lowercase();
            }
            std::str::from_utf8(&lower_buf[..raw_name.len()]).unwrap()
        } else {
            owned_lower = html[ns..ne].to_ascii_lowercase();
            owned_lower.as_str()
        };
        let id = tag_id(tag);
        if close {
            i = if src.get(ne) == Some(&b'>') {
                ne + 1
            } else {
                html[ne..].find('>').map_or(len, |x| ne + x + 1)
            };
            if if id > 0 {
                open_counts[id as usize] == 0
            } else {
                open_custom == 0
            } {
                continue;
            }
            if let Some(j) = stack.iter().rposition(|&(idx, _)| {
                n[idx].tag_id == id
                    && (id != 0 || n[idx].tag(html.into()).eq_ignore_ascii_case(tag))
            }) {
                n[stack[j].0].rank = start as u32;
                while stack.len() > j {
                    paragraph = pop(&mut n, &mut stack, &mut open_counts, &mut open_custom);
                }
            }
            continue;
        }
        if paragraph != 0
            && matches!(
                id,
                TAG_ADDRESS
                    | TAG_ARTICLE
                    | TAG_ASIDE
                    | TAG_BLOCKQUOTE
                    | TAG_DETAILS
                    | TAG_DIV
                    | TAG_DL
                    | TAG_DT
                    | TAG_DD
                    | TAG_FIELDSET
                    | TAG_FIGCAPTION
                    | TAG_FIGURE
                    | TAG_FOOTER
                    | TAG_FORM
                    | TAG_H1
                    | TAG_H2
                    | TAG_H3
                    | TAG_H4
                    | TAG_H5
                    | TAG_H6
                    | TAG_HEADER
                    | TAG_HR
                    | TAG_LI
                    | TAG_MAIN
                    | TAG_MENU
                    | TAG_NAV
                    | TAG_OL
                    | TAG_P
                    | TAG_PRE
                    | TAG_SEARCH
                    | TAG_SECTION
                    | TAG_TABLE
                    | TAG_UL
            )
        {
            let target = paragraph;
            while stack.len() >= target {
                paragraph = pop(&mut n, &mut stack, &mut open_counts, &mut open_custom);
            }
        }
        let (implicit, has_open) = match id {
            TAG_LI => (
                Some(("li", "ul ol menu")),
                open_counts[TAG_LI as usize] != 0,
            ),
            TAG_DT | TAG_DD => (
                Some(("dt dd", "dl")),
                (open_counts[TAG_DT as usize] | open_counts[TAG_DD as usize]) != 0,
            ),
            TAG_TR => (Some(("tr", "table")), open_counts[TAG_TR as usize] != 0),
            TAG_TD | TAG_TH => (
                Some(("td th", "tr table")),
                (open_counts[TAG_TD as usize] | open_counts[TAG_TH as usize]) != 0,
            ),
            TAG_OPTION => (
                Some(("option", "select datalist")),
                open_counts[TAG_OPTION as usize] != 0,
            ),
            TAG_BODY => (Some(("head", "html")), open_counts[TAG_HEAD as usize] != 0),
            _ => (None, false),
        };
        if has_open && let Some((wanted, stop)) = implicit {
            for j in (0..stack.len()).rev() {
                let name = n[stack[j].0].tag(html.into());
                if stop
                    .split_whitespace()
                    .any(|x| name.eq_ignore_ascii_case(x))
                {
                    break;
                }
                if wanted
                    .split_whitespace()
                    .any(|x| name.eq_ignore_ascii_case(x))
                {
                    while stack.len() > j {
                        paragraph = pop(&mut n, &mut stack, &mut open_counts, &mut open_custom);
                    }
                    break;
                }
            }
        }
        let first = attrs.len();
        let offset = |b: &[u8]| {
            if b.is_empty() {
                Span::default()
            } else {
                Span {
                    off: (b.as_ptr() as usize - src.as_ptr() as usize) as u32,
                    len: b.len() as u32,
                }
            }
        };
        let (gt, self_close) = if src.get(ne) == Some(&b'>') {
            (ne, false)
        } else {
            scan_attrs(src, ne, |key, value| {
                attrs.push(Attr {
                    key: offset(key),
                    value: offset(value),
                })
            })
        };
        i = (gt + 1).min(len);
        let idx = n.len();
        let mut node = Node {
            tag_id: id,
            data: Span::new(ns, ne),
            parent: stack.last().map_or(0, |x| x.0 as u32),
            end: idx as u32 + 1,
            first: first as u32,
            count: (attrs.len() - first) as u32,
            ..Node::default()
        };
        if node.count != 0 {
            node.bits = names(node, html.into(), &attrs);
        }
        n.push(node);
        if matches!(
            id,
            TAG_AREA
                | TAG_BASE
                | TAG_BR
                | TAG_COL
                | TAG_EMBED
                | TAG_HR
                | TAG_IMG
                | TAG_INPUT
                | TAG_LINK
                | TAG_META
                | TAG_PARAM
                | TAG_SOURCE
                | TAG_TRACK
                | TAG_WBR
                | TAG_KEYGEN
        ) || self_close && matches!(id, TAG_SVG | TAG_MATH | TAG_IFRAME | TAG_TEMPLATE)
        {
            continue;
        }
        if matches!(
            id,
            TAG_SCRIPT | TAG_TITLE | TAG_TEXTAREA | TAG_IFRAME | TAG_STYLE | TAG_SVG
        ) {
            let (end, after) = if tag == "svg"
                && src[i..].starts_with(b"</")
                && node.parent != 0
                && html[i + 2..name_end(src, i + 2)]
                    .eq_ignore_ascii_case(n[node.parent as usize].tag(html.into()))
            {
                (i, i)
            } else if tag == "svg" {
                (i, skip_nested(src, i, b"svg"))
            } else {
                raw_close(src, i, tag.as_bytes())
            };
            let typ = node
                .attr(html.into(), &attrs, "type")
                .unwrap_or("")
                .to_ascii_lowercase();
            let rcdata = matches!(tag, "title" | "textarea");
            if end > i
                && (end - i <= 256
                    || rcdata
                    || typ == "application/ld+json"
                    || typ.starts_with("math/tex"))
            {
                n.push(Node {
                    data: Span::new(i, end),
                    kind: if rcdata { 1 } else { 2 },
                    parent: idx as u32,
                    end: n.len() as u32 + 1,
                    ..Node::default()
                });
                n[idx].end = n.len() as u32;
            }
            if tag == "script" {
                n[idx].rank = (end - i) as u32
            }
            i = after;
            continue;
        }
        if stack.len() < RC_MAX_DOM_DEPTH {
            stack.push((idx, paragraph));
            if id > 0 {
                open_counts[id as usize] += 1;
            } else {
                open_custom += 1;
            }
            if id == TAG_P {
                paragraph = stack.len();
            }
            if matches!(id, TAG_TD | TAG_TH | TAG_TABLE) {
                paragraph = 0;
            }
        }
    }
    while !stack.is_empty() {
        pop(&mut n, &mut stack, &mut open_counts, &mut open_custom);
    }
    n[0].end = n.len() as u32;
    (n, attrs)
}

fn classify(s: &Signals) -> i32 {
    let (path, h) = (s.path, s.hints);
    let sells = s.prices >= 5 || s.products >= 12 || s.carts >= 3;
    if h & 1 != 0 || path == 3 || s.forum >= 2 || s.forum > 0 && s.posts >= 3 && path != 0 {
        3
    } else if path == 1 || s.manual >= 100 {
        1
    } else if h & 2 != 0 || h & 12 == 12 {
        4
    } else if path == 6 || h & 16 != 0 && !(path == 4 && sells) {
        6
    } else if path == 4 && (sells || h & 40 != 0) {
        4
    } else if path == 0 {
        0
    } else if h & 64 != 0 && h & 128 == 0 && !matches!(path, -2 | 5) {
        if s.products >= 30 && s.carts != 1 {
            4
        } else {
            6
        }
    } else if path == 5 {
        5
    } else if path != -2 && h & 128 != 0 {
        0
    } else if path == -1 && s.code >= 4 {
        1
    } else if s.prices >= 10 && s.products >= 5 {
        4
    } else if path == -1 && s.paragraphs * 5 >= (s.own + 1) * 4 {
        0
    } else if s.linked >= (s.own + 1) * 2 && s.paragraphs < 1500 || path == -2 && s.articles >= 8 {
        5
    } else {
        2
    }
}

#[derive(Clone, Copy, Default)]
struct Stat {
    text: u64,
    link: u64,
    prose: u64,
    own: u64,
    paragraphs: u64,
    has: u32,
    prices: u32,
    links: u32,
}
#[derive(Default)]
struct Mode {
    all: bool,
    teasers: bool,
    fallback: bool,
    reveal: bool,
    relaxed: bool,
    shows_main: bool,
}
fn analyze(n: &mut [Node], facts: &[Fact], kind: i32, m: &Mode) -> Vec<Stat> {
    let mut stats = vec![Stat::default(); n.len()];
    for i in (1..n.len()).rev() {
        let f = facts[i].flags;
        let v = if f & F_IN_PRE != 0 { 0 } else { n[i].bits };
        let mut a = stats[i];
        if n[i].kind != 0 {
            a.text = facts[i].weight as u64;
            if f & F_IN_LINK != 0 {
                a.link = a.text;
                if a.text >= 80 && kind == 2 {
                    a.prose = a.text
                }
            } else if a.text >= 20 || f & F_IN_PRE != 0 {
                a.own = a.text;
                a.prose = a.text
            }
        }
        a.links += u32::from(f & F_LINK != 0);
        a.prices += u32::from(f & F_PRICE != 0);
        if f & F_BLOCK != 0 && a.own >= 60 && a.link * 2 < a.text {
            a.paragraphs += a.own
        }
        a.has |= f;
        stats[i] = a;
        let is_section = matches!(kind, 2 | 4 | 5) && v & (V_BANNER_BUT_PROMO | V_BAR) == 0
            || kind == 6 && f & F_IN_CONTENT != 0 && v & V_BANNER_BUT_MODAL == 0;
        let links = a.link * 5 >= a.text * 2;
        let noisy = a.has & (F_MAIN | F_ARTICLE | F_H1) == 0
            && (f & F_HEADER != 0 && f & F_IN_CONTENT == 0 && a.prose < 200
                || match noise(v) {
                    V_CONTROL => true,
                    V_UNSEEN => a.has & F_HEADING == 0,
                    V_BANNER => {
                        !(is_section && kind == 2 && f & (F_IN_LINK | F_HEADING) != 0)
                            && a.text < 1200
                            && !(is_section
                                && a.has & F_HEADING != 0
                                && a.text >= 100
                                && a.has & F_FIELD == 0)
                    }
                    V_SHARE | V_FOOTER => links && !m.relaxed,
                    V_LINKS => {
                        links
                            && !m.relaxed
                            && !(a.prices > 0
                                && a.links > 0
                                && (40..1200).contains(&a.text)
                                && a.has & F_BLOCK != 0)
                    }
                    V_TEASERS => {
                        links
                            && !m.relaxed
                            && (!m.teasers || f & F_IN_CONTENT == 0 || a.has & F_HEADING == 0)
                    }
                    _ => false,
                });
        let list = kind == 4 || kind == 2 && (v & V_PANEL != 0 || f & F_PANEL != 0);
        let twin = n[i].traits & T_TWIN != 0
            && v & V_MODAL == 0
            && a.has & F_FIELD == 0
            && a.has & F_HEADING != 0
            && if list {
                a.text >= 200
            } else {
                matches!(kind, 2 | 6) && a.text - a.link >= 300 && a.link * 2 < a.text
            };
        let hidden = f & F_HIDDEN != 0
            && !twin
            && !(m.relaxed && a.prices >= 3 && v & V_MODAL == 0)
            && !(v & V_MODAL == 0
                && (m.shows_main && f & F_IN_CONTENT != 0
                    || (m.reveal
                        || v & V_PANEL != 0
                        || f & F_PANEL != 0
                        || a.prose >= 200 && a.has & F_FIELD == 0 && !matches!(kind, 0 | 1))
                        && a.prose >= 40
                        && a.link * 2 < a.text));
        n[i].drop = u8::from(
            f & F_IGNORE != 0
                || !m.all
                    && (f & F_NAV != 0
                        || f & F_ASIDE != 0 && v & V_CALLOUT == 0 && !m.relaxed
                        || f & F_FALLBACK != 0 && !m.fallback
                        || hidden
                        || noisy),
        );
        if n[i].drop != 0 {
            stats[n[i].parent as usize].has |= f & (F_FIELD | F_NAV);
            continue;
        }
        let p = &mut stats[n[i].parent as usize];
        p.text += a.text;
        p.link += a.link;
        p.prose += a.prose;
        p.paragraphs += a.paragraphs;
        p.has |= a.has;
        p.links += a.links;
        p.prices += a.prices;
        if f & F_BLOCK == 0 {
            p.own += a.own
        }
    }
    stats
}
fn kept(n: &[Node], root: usize) -> impl Iterator<Item = usize> + '_ {
    let mut i = root + 1;
    std::iter::from_fn(move || {
        while i < n[root].end as usize {
            let x = i;
            if n[i].drop == 0 {
                i += 1;
                return Some(x);
            }
            i = n[i].end as usize;
        }
        None
    })
}
fn dense(n: &[Node], f: &[Fact], st: &[Stat], mut root: usize, percent: u64, text: bool) -> usize {
    let measure = |i: usize| if text { st[i].text } else { st[i].prose };
    let total = measure(root);
    if total == 0 || !text && total < 200 {
        return root;
    }
    loop {
        let mut i = root + 1;
        while i < n[root].end as usize {
            if n[i].drop == 0
                && n[i].kind == 0
                && f[i].flags & F_NONCONTAINER == 0
                && measure(i) * 100 >= total * percent
            {
                break;
            }
            i = n[i].end as usize
        }
        if i >= n[root].end as usize {
            return root;
        }
        root = i;
    }
}
fn scope(n: &[Node], f: &[Fact], st: &[Stat], kind: i32, section: bool) -> usize {
    let main = kept(n, 0)
        .filter(|&i| {
            f[i].flags & F_MAIN != 0 && (st[i].text >= 400 || st[i].text * 3 >= st[0].text)
        })
        .max_by_key(|&i| (st[i].text, std::cmp::Reverse(i)))
        .unwrap_or(0);
    let total = st[main];
    if let Some(i) = kept(n, main)
        .filter(|&i| f[i].flags & F_ARTICLE != 0)
        .max_by_key(|&i| (st[i].text, std::cmp::Reverse(i)))
    {
        let a = st[i];
        if kind != 3
            && a.prose >= 200
            && a.prose * 2 > total.prose
            && !(kind == 4 && a.text * 2 < total.text)
            && (main == 0 || (total.link - a.link) * 2 >= total.text - a.text)
        {
            return i;
        }
    }
    let page = st[0];
    if main != 0 {
        let outside = page.paragraphs - total.paragraphs;
        return if !matches!(kind, 0 | 1) && outside >= 1000 && outside * 5 >= total.paragraphs * 3 {
            0
        } else {
            main
        };
    }
    let root = dense(n, f, st, 0, 75, kind == 4);
    let r = st[root];
    if section && r.prose < 400 && r.text * 6 < page.text {
        return dense(n, f, st, 0, 75, true);
    }
    if r.text * 3 < page.text
        && page.text * 2 > (page.link + page.paragraphs) * 2 + r.text
        && page.has & F_H1 != 0
        && r.has & F_H1 == 0
    {
        dense(n, f, st, 0, 75, true)
    } else {
        root
    }
}

fn noise(v: u64) -> u64 {
    let mask = v
        & (V_UNSEEN
            | V_CONTROL
            | V_BANNER
            | V_COMMENTS
            | V_FOOTER
            | V_LINKS
            | V_TEASERS
            | V_SHARE
            | V_COMPANION);
    if mask == 0 {
        return 0;
    }
    for bit in [
        V_UNSEEN,
        V_CONTROL,
        V_BANNER,
        V_COMMENTS,
        V_FOOTER,
        V_LINKS,
        V_TEASERS,
        V_SHARE,
        V_COMPANION,
    ] {
        if mask & bit != 0 {
            return bit;
        }
    }
    0
}
fn children(n: &[Node], root: usize) -> impl Iterator<Item = usize> + '_ {
    let mut i = root + 1;
    std::iter::from_fn(move || {
        while i < n[root].end as usize {
            let j = i;
            i = n[i].end as usize;
            if n[j].drop == 0 {
                return Some(j);
            }
        }
        None
    })
}
struct Page<'a> {
    src: Source<'a>,
    attrs: &'a [Attr],
    n: &'a mut [Node],
    f: &'a [Fact],
    sig: &'a Signals,
    st: Vec<Stat>,
    kind: i32,
    dropped: Vec<usize>,
}
fn regressed(a: Stat, b: Stat) -> bool {
    b.text * 2 < a.text || b.prose * 4 < a.prose * 3
}
impl Page<'_> {
    fn scope(&self) -> usize {
        scope(
            self.n,
            self.f,
            &self.st,
            self.kind,
            self.sig.hints & 1024 != 0,
        )
    }
    fn next(&self, i: &mut usize, root: usize) -> bool {
        *i = if self.n[*i].drop != 0 {
            self.n[*i].end as usize
        } else {
            *i + 1
        };
        while *i < self.n[root].end as usize && self.n[*i].drop != 0 {
            *i = self.n[*i].end as usize;
        }
        *i < self.n[root].end as usize
    }
    fn adjust(&mut self, mut i: usize, restore: bool) {
        let t = self.st[i];
        self.n[i].drop = u8::from(!restore);
        while i != 0 {
            i = self.n[i].parent as usize;
            let a = &mut self.st[i];
            if restore {
                a.text += t.text;
                a.link += t.link;
                a.prose += t.prose;
                a.paragraphs += t.paragraphs;
                a.links += t.links;
                a.prices += t.prices;
            } else {
                a.text -= t.text;
                a.link -= t.link;
                a.prose -= t.prose;
                a.paragraphs -= t.paragraphs;
                a.links -= t.links;
                a.prices -= t.prices;
            }
            if self.n[i].drop != 0 {
                break;
            }
        }
    }
    fn remove(&mut self, i: usize) {
        self.dropped.push(i);
        self.adjust(i, false);
    }
    fn finish(&mut self, rollback: bool) {
        if rollback {
            while let Some(i) = self.dropped.pop() {
                self.adjust(i, true)
            }
        }
        self.dropped.clear();
    }
    fn usurpers(&mut self) {
        let chosen = self.scope();
        let mut visible = true;
        let mut i = 0;
        while self.next(&mut i, 0) {
            let t = self.st[i];
            if self.f[i].flags & F_HIDDEN != 0
                && self.f[i].flags & F_PANEL == 0
                && self.n[i].bits & (V_PANEL | V_MODAL) == 0
                && t.prose >= 200
                && t.link * 2 < t.text
            {
                visible &= !self.n[i].range(i).contains(&chosen);
                self.remove(i)
            }
        }
        if !self.dropped.is_empty() {
            let left = if visible { self.st[chosen].text } else { 0 };
            self.finish(left * 2 >= self.st[self.scope()].text)
        }
    }
    fn foreign(&self, i: usize) -> bool {
        let v = self.n[i].bits;
        if matches!(self.kind, 4 | 6)
            && self.n[i].traits & T_RELATED != 0
            && self.st[i].text >= 40
            && self.st[i].has & F_H1 == 0
        {
            return true;
        }
        match self.kind {
            3 => {
                v & V_THREAD != 0
                    || noise(v) == V_FOOTER
                    || self.f[i].flags & F_PERSON != 0
                    || self.sig.hints & 256 != 0 && noise(v) == V_COMMENTS
            }
            4 | 5 => v & V_LIST != 0 || noise(v) == V_FOOTER,
            6 => v & V_SHOP != 0 || noise(v) == V_FOOTER,
            2 => noise(v) == V_FOOTER,
            _ => false,
        }
    }
    fn drop_foreign(&mut self) {
        let before = self.st[0];
        let mut i = 0;
        while self.next(&mut i, 0) {
            if !self.foreign(i) {
                continue;
            }
            let t = self.st[i];
            if self.kind == 6
                && self.n[i].bits & V_REVIEW != 0
                && t.has & F_FIELD == 0
                && t.link * 5 <= t.text
                && t.paragraphs * 2 >= self.st[0].paragraphs
                && (self.n[i].bits & V_TESTIMONIAL != 0 || t.has & (F_ARTICLE | F_MAIN) != 0)
            {
                i = self.n[i].end as usize - 1;
                continue;
            }
            if self.f[i].flags & (F_MAIN | F_ARTICLE) != 0
                || t.has & F_H1 != 0
                || self.st[0].text < t.text + 200
                || t.has & (F_ARTICLE | F_MAIN) != 0 && t.prose * 2 > self.st[0].prose
                || noise(self.n[i].bits) == V_FOOTER
                    && before.prose >= 2000
                    && t.prose * 5 > before.prose
            {
                continue;
            }
            self.remove(i);
        }
        self.finish(self.kind != 6 && self.st[0].text * 5 < before.text * 2)
    }
    fn comments(&mut self) -> bool {
        let total = self.st[0].paragraphs;
        let mut i = 0;
        while self.next(&mut i, 0) {
            let v = self.n[i].bits;
            let t = self.st[i];
            if t.has & F_H1 == 0
                && (noise(v) == V_COMMENTS
                    || (noise(v) == V_FOOTER || v & V_WINDOW != 0) && t.paragraphs * 3 <= total * 2)
            {
                self.remove(i)
            }
        }
        let rollback = self.st[0].paragraphs < total && self.st[0].paragraphs < 200;
        self.finish(rollback);
        !rollback
    }
    fn leading(&mut self, root: usize) {
        let total = self.st[root];
        if total.has & F_HEADING == 0 {
            return;
        }
        let mut i = root;
        while self.next(&mut i, root) {
            let t = self.st[i];
            if self.f[i].flags & F_HEADING != 0 {
                break;
            }
            if t.text == 0 || t.has & F_HEADING != 0 {
                continue;
            }
            if t.link * 5 >= t.text * 4
                && t.link <= u64::from(t.links) * 40
                && t.has & F_SOURCE == 0
            {
                self.remove(i)
            } else if self.n[i].kind != 0 {
                break;
            }
        }
        self.finish(regressed(total, self.st[root]))
    }
    fn around_heading(&self, root: usize) -> usize {
        let total = self.st[root];
        let pct = if self.kind != 6 && total.text < 1500 {
            75
        } else {
            50
        };
        if let Some(mut i) = kept(self.n, root).find(|&i| self.f[i].flags & F_H1 != 0) {
            while i != root {
                let a = self.st[i];
                if a.paragraphs * 2 >= total.paragraphs
                    && a.text * 100 >= total.text * pct
                    && a.prose >= 200
                {
                    return i;
                }
                i = self.n[i].parent as usize;
            }
        }
        root
    }
    fn join(&mut self, root: usize) -> usize {
        let mut other = Vec::new();
        let mut j = root;
        for _ in 0..5 {
            if j == 0 {
                break;
            }
            let parent = self.n[j].parent as usize;
            let mut added = 0;
            for i in children(self.n, parent) {
                if i == j || self.n[i].kind != 0 {
                    continue;
                }
                let a = self.st[i];
                if i < j
                    && noise(self.n[i].bits) == 0
                    && !self.foreign(i)
                    && self.n[i].bits & V_WINDOW == 0
                    && a.has & (F_NAV | F_FIELD) == 0
                    && a.paragraphs >= 100
                    && a.link * 2 < a.text
                {
                    added += a.text;
                } else if a.has & F_H1 == 0 || a.text >= 300 {
                    other.push(i)
                }
            }
            if added * 2 > self.st[root].text * 3 {
                break;
            }
            if added > 0 {
                for i in other {
                    self.remove(i)
                }
                self.finish(false);
                return parent;
            }
            j = parent;
        }
        root
    }
    fn column(&self, mut root: usize) -> usize {
        let total = self.st[root].paragraphs;
        if total < 200 {
            return root;
        }
        let mut named = 0;
        for i in kept(self.n, root) {
            let a = self.st[i];
            if a.paragraphs * 4 >= total * 3
                && self.f[i].flags & F_BODY != 0
                && (named == 0 || a.paragraphs * 20 >= self.st[named].paragraphs * 19)
            {
                named = i
            }
        }
        if named != 0 {
            return named;
        }
        let pct = if root == 0 { 75 } else { 90 };
        let class = |i: usize| self.n[i].attr(self.src, self.attrs, "class").unwrap_or("");
        loop {
            let mut next = root;
            let mut before = 0;
            let mut title = false;
            for i in children(self.n, root) {
                let t = self.st[i];
                if self.n[i].kind == 0
                    && self.f[i].flags & F_NONCONTAINER == 0
                    && t.paragraphs * 100 >= total * pct
                {
                    if title && before * 20 >= total
                        || children(self.n, root).any(|j| {
                            j != i
                                && self.st[j].paragraphs > total / 10
                                && self.n[j].tag(self.src) == self.n[i].tag(self.src)
                                && class(i) == class(j)
                        })
                    {
                        return root;
                    }
                    next = i;
                    break;
                }
                before += t.paragraphs;
                if t.has & F_H1 != 0 {
                    title = true;
                    before = 0
                }
            }
            if root == next {
                return root;
            }
            root = next;
        }
    }
    fn companions(&mut self, root: usize) -> bool {
        let before = self.st[root];
        let (mut first, mut last) = (0, 0);
        let (mut farms, mut lines) = (Vec::new(), Vec::new());
        let mut linked = 0;
        let mut i = root;
        while self.next(&mut i, root) {
            let t = self.st[i];
            let f = self.f[i].flags;
            let v = self.n[i].bits;
            if self.n[i].kind != 0
                || f & (F_MAIN | F_ARTICLE) != 0
                || t.has & (F_H1 | F_SOURCE | F_QUOTE) != 0
                || t.prose * 4 >= before.prose
            {
                continue;
            }
            if matches!(noise(v), V_COMPANION | V_SHARE | V_TEASERS)
                || f & F_CAPTION != 0
                || t.text < 120 && (f & F_TIME != 0 || v & V_STAMP != 0)
            {
                self.remove(i);
                continue;
            }
            if f & F_BLOCK != 0
                && t.paragraphs == 0
                && t.links >= 5
                && t.link * 5 >= t.text * 4
                && t.link < u64::from(t.links) * 100
            {
                if !(self.kind == 2 && t.text * 5 >= before.text) {
                    farms.push(i)
                }
                i = self.n[i].end as usize - 1;
                continue;
            }
            if self.kind == 6
                && f & F_GRID != 0
                && t.has & (F_PRE | F_MEDIA) == 0
                && t.paragraphs * 5 <= t.text
                && t.link * 5 >= t.text * 2
            {
                let (mut cards, mut other) = (0, 0);
                for j in children(self.n, i) {
                    let a = self.st[j];
                    if a.text == 0 {
                        continue;
                    }
                    if a.links > 0 && a.link * 5 >= a.text {
                        cards += 1
                    } else {
                        other += 1
                    }
                }
                if cards >= 3 && other * 4 <= cards {
                    self.remove(i);
                    continue;
                }
            }
            if f & F_LINE != 0
                && !(self.kind == 2 && self.n[i].traits & T_LIST_ITEM != 0)
                && t.link * 2 > t.text
                && t.text < 600
            {
                linked += t.text;
                lines.push(i);
                i = self.n[i].end as usize - 1;
            }
        }
        if farms.len() <= 4 {
            for i in farms {
                self.remove(i)
            }
        }
        if linked * 4 <= before.text {
            for i in lines {
                self.remove(i)
            }
        }
        for j in kept(self.n, root) {
            let t = self.st[j];
            if self.f[j].flags & (F_BLOCK | F_HEADING) == F_BLOCK
                && t.own >= 60
                && t.link * 2 < t.text
            {
                if first == 0 {
                    first = j
                }
                last = j;
            }
        }
        i = root;
        while self.next(&mut i, root) {
            let t = self.st[i];
            let f = self.f[i].flags;
            if self.n[i].kind != 0
                || t.has & (F_H1 | F_SOURCE | F_QUOTE) != 0
                || self.n[i].traits & T_SOURCE_HEADING != 0
            {
                continue;
            }
            let head = first != 0 && self.n[i].end as usize <= first;
            let tail = last != 0 && i >= self.n[last].end as usize;
            let byline = self.n[i].bits & V_BYLINE != 0
                || self.n[i].traits & T_BYLINE != 0
                || t.has & F_TIME != 0;
            let note =
                i == last && first != last && f & F_ITALIC != 0 && t.links > 0 && t.text < 600;
            if head && (byline && t.text < 200 || f & F_DESCRIPTION != 0)
                || tail && (f & F_HEADING != 0 || f & F_ITALIC != 0 && t.text < 200)
                || note
            {
                self.remove(i)
            }
        }
        let rollback = regressed(before, self.st[root]);
        self.finish(rollback);
        !rollback
    }
    fn trim(&mut self, m: &Mode) -> (usize, bool) {
        if !m.reveal && !matches!(self.kind, 0 | 1) {
            self.usurpers()
        }
        self.drop_foreign();
        let article = self.sig.hints & (128 | 512) != 0;
        let mut trim = self.sig.path != -2 && matches!(self.kind, 0 | 2 | 6);
        if trim
            && !article
            && !(self.kind == 0
                && self.st[0].has & F_ARTICLE != 0
                && kept(self.n, 0).any(|i| {
                    self.f[i].flags & F_ARTICLE != 0
                        && self.st[i].has & F_H1 != 0
                        && self.st[i].prose >= 1500
                }))
            && kept(self.n, 0).any(|i| {
                noise(self.n[i].bits) == V_COMMENTS
                    && self.st[i].paragraphs * 2 > self.st[0].paragraphs
            })
        {
            trim = false
        }
        if trim && self.kind == 0 {
            trim = self.comments()
        }
        let mut root = self.scope();
        self.leading(root);
        if matches!(self.kind, 2 | 4 | 5 | 6) {
            root = self.around_heading(root)
        }
        if matches!(self.kind, 4 | 5) {
            return (self.join(root), false);
        }
        if !trim {
            return (root, false);
        }
        let (mut short, mut first, mut longest, mut titled) = (0, 0, 0, 0);
        let (mut outer_end, mut body_end, mut inside) = (0, 0, 0);
        for i in kept(self.n, 0) {
            let t = self.st[i];
            if i >= body_end && self.f[i].flags & F_BODY != 0 {
                body_end = self.n[i].end as usize;
                short = if short == 0 && (80..200).contains(&t.text) && t.link * 5 <= t.text {
                    i
                } else {
                    usize::MAX
                }
            }
            if article && self.f[i].flags & F_ARTICLE != 0 {
                let nested = i < outer_end;
                if !nested {
                    inside += t.prose;
                    outer_end = self.n[i].end as usize
                }
                if t.prose < 200 {
                    continue;
                }
                if longest == 0 || t.prose > self.st[longest].prose {
                    longest = i
                }
                if nested {
                    continue;
                }
                if first == 0 {
                    first = i
                }
                if t.has & F_H1 != 0 && (titled == 0 || t.prose > self.st[titled].prose) {
                    titled = i
                }
            }
        }
        if short != 0
            && short != usize::MAX
            && self.st[0].paragraphs - self.st[short].paragraphs < 200
        {
            return (short, true);
        }
        let lead = if titled != 0 {
            titled
        } else if first != 0 && first == longest && self.st[first].prose * 5 >= inside {
            first
        } else {
            0
        };
        if lead != 0
            && self.st[lead].prose * 2 >= self.st[longest].prose
            && self.st[lead].prose > self.st[0].prose - inside
        {
            root = lead
        }
        let b = self.st[root];
        let column = if self.kind == 6 && b.has & F_H1 != 0 {
            root
        } else {
            self.column(root)
        };
        let a = self.st[column];
        if a.paragraphs < 200
            || a.link * 2 >= a.text
            || a.paragraphs * 3 < b.text - b.link
            || root != 0 && b.link * 2 >= b.text
        {
            return (root, false);
        }
        if self.companions(column) {
            (dense(self.n, self.f, &self.st, column, 95, false), false)
        } else {
            (column, false)
        }
    }
}

pub(crate) fn distill(
    src: Source<'_>,
    attrs: &[Attr],
    n: &mut [Node],
    f: &[Fact],
    sig: &Signals,
    all: bool,
) -> (i32, usize, bool) {
    let kind = classify(sig);
    // Highlighter tokens such as "comment" are code, not page furniture.
    for (node, fact) in n.iter_mut().zip(f) {
        if fact.flags & F_IN_PRE != 0 {
            node.bits &= V_GUTTER;
        }
    }
    let mut mode = Mode {
        all,
        ..Mode::default()
    };
    let st = analyze(n, f, kind, &mode);
    if all {
        return (kind, 0, false);
    }
    let mut page = Page {
        src,
        attrs,
        n,
        f,
        sig,
        kind,
        st,
        dropped: vec![],
    };
    let (mut fallback, mut hidden, mut teasers) = (0, 0, false);
    for (i, node) in page.n.iter().enumerate() {
        if node.drop == 0 {
            continue;
        }
        if f[i].flags & F_FALLBACK != 0 {
            fallback += page.st[i].text
        }
        if f[i].flags & F_HIDDEN != 0 && node.bits & V_MODAL == 0 {
            hidden += page.st[i].prose
        }
        teasers |= noise(node.bits) == V_TEASERS;
    }
    let main = page.st[page.scope()];
    if teasers && (main.prose < 200 || main.prose * 5 < main.text * 2) {
        mode.teasers = true;
        page.st = analyze(page.n, f, kind, &mode)
    }
    let (mut root, mut whole) = page.trim(&mode);
    let mut size = page.st[root].text;
    if size < 500 && fallback > size * 2 && (fallback >= 500 || size < 40) {
        mode.fallback = true;
        page.st = analyze(page.n, f, kind, &mode);
        (root, whole) = page.trim(&mode);
        size = page.st[root].text;
    }
    if size < 500 && hidden > size && (hidden >= 500 || size < 40) {
        mode.reveal = true;
        page.st = analyze(page.n, f, kind, &mode);
        (root, whole) = page.trim(&mode);
        size = page.st[root].text;
    }
    if size < 200 && !whole && !(kind == 4 && page.st[root].prices > 0 && size >= 40) {
        let saved: Vec<_> = page.n.iter().map(|x| x.drop).collect();
        mode.relaxed = true;
        for show in [false, true] {
            mode.shows_main = show;
            page.st = analyze(page.n, f, kind, &mode);
            let candidate = page.scope();
            let a = page.st[candidate];
            if !show && a.text - a.link >= 200 || a.prices >= 3 {
                return (kind, candidate, false);
            }
        }
        for (node, drop) in page.n.iter_mut().zip(saved) {
            node.drop = drop
        }
    }
    (kind, root, whole)
}
