//! Linear-time zero-DOM HTML tag/class/id filter for `includeTags` / `excludeTags`.
//! Preserves `<head>` metadata so titles, canonical URLs, and JSON-LD remain intact.

const MAX_DEPTH: usize = 512;

const MAX_SELECTOR_BYTES: usize = 512;
/// One bit per compound in [`State`].
const MAX_COMPOUNDS: usize = 64;

/// Simple selectors that one element must satisfy together, e.g. `div.a.b#c`.
#[derive(Debug, Clone, Default)]
struct Compound {
    tag: Option<String>,
    classes: Vec<String>,
    id: Option<String>,
    /// Joined to the previous compound by `>` rather than by descent.
    child: bool,
}

impl Compound {
    fn parse(token: &str) -> Option<Self> {
        let mut out = Self::default();
        let mut rest = token;
        while !rest.is_empty() {
            let kind = rest.as_bytes()[0];
            let body = if matches!(kind, b'.' | b'#') {
                &rest[1..]
            } else {
                rest
            };
            let end = body.find(['.', '#']).unwrap_or(body.len());
            if end > 0 {
                let name = body[..end].to_string();
                match kind {
                    b'.' => out.classes.push(name),
                    b'#' => out.id = Some(name),
                    _ => out.tag = Some(name),
                }
            }
            rest = &body[end..];
        }
        (out.tag.is_some() || !out.classes.is_empty() || out.id.is_some()).then_some(out)
    }

    fn matches(&self, tag: &str, id_val: Option<&str>, class_val: Option<&str>) -> bool {
        if let Some(t) = &self.tag
            && !t.eq_ignore_ascii_case(tag)
        {
            return false;
        }
        if let Some(want_id) = &self.id
            && !id_val.is_some_and(|v| v.eq_ignore_ascii_case(want_id))
        {
            return false;
        }
        self.classes.iter().all(|want| {
            class_val.is_some_and(|v| {
                v.split_ascii_whitespace()
                    .any(|c| c.eq_ignore_ascii_case(want))
            })
        })
    }
}

/// Per-element match progress of one selector, as compound bitmasks.
#[derive(Debug, Clone, Copy, Default)]
struct State {
    /// Prefixes ending exactly at this element.
    here: u64,
    /// Prefixes ending at this element or any ancestor.
    path: u64,
}

/// Compound selectors chained by descendant or `>` combinators.
#[derive(Debug, Clone)]
struct Selector(Vec<Compound>);

impl Selector {
    fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim();
        if s.is_empty() || s.len() > MAX_SELECTOR_BYTES {
            return None;
        }
        let mut chain: Vec<Compound> = Vec::new();
        let mut child = false;
        for token in s.replace('>', " > ").split_ascii_whitespace() {
            if token == ">" {
                if child || chain.is_empty() {
                    return None;
                }
                child = true;
                continue;
            }
            let mut compound = Compound::parse(token)?;
            compound.child = std::mem::take(&mut child);
            chain.push(compound);
        }
        (!child && !chain.is_empty() && chain.len() <= MAX_COMPOUNDS).then_some(Self(chain))
    }

    /// Returns the element's state and whether the whole selector matches it.
    fn step(
        &self,
        parent: State,
        tag: &str,
        id_val: Option<&str>,
        class_val: Option<&str>,
    ) -> (State, bool) {
        let mut here = 0u64;
        for (i, compound) in self.0.iter().enumerate() {
            let above = if compound.child {
                parent.here
            } else {
                parent.path
            };
            if (i == 0 || above & (1 << (i - 1)) != 0) && compound.matches(tag, id_val, class_val) {
                here |= 1 << i;
            }
        }
        let state = State {
            here,
            path: parent.path | here,
        };
        (state, here & (1 << (self.0.len() - 1)) != 0)
    }
}

/// Filters HTML by `include_tags` / `exclude_tags` selectors in a single O(N) pass.
pub fn filter_html_tags(html: &str, include_tags: &[String], exclude_tags: &[String]) -> String {
    let includes: Vec<Selector> = include_tags
        .iter()
        .take(32)
        .filter_map(|s| Selector::parse(s))
        .collect();
    let excludes: Vec<Selector> = exclude_tags
        .iter()
        .take(32)
        .filter_map(|s| Selector::parse(s))
        .collect();
    if includes.is_empty() && excludes.is_empty() {
        return html.to_string();
    }

    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len.min(1024 * 1024));

    #[derive(Clone)]
    struct Frame<'a> {
        tag: &'a str,
        inc: bool,
        exc: bool,
        head: bool,
    }
    let mut stack: Vec<Frame> = Vec::with_capacity(32);
    // One `State` per selector for each frame on `stack`, includes first.
    let width = includes.len() + excludes.len();
    let mut compounds = includes.iter().chain(&excludes).flat_map(|s| &s.0);
    let need_id = compounds.clone().any(|c| c.id.is_some());
    let need_class = compounds.any(|c| !c.classes.is_empty());
    let mut states: Vec<State> = Vec::new();
    let (mut inc_depth, mut exc_depth, mut head_depth) = (0usize, 0usize, 0usize);
    let has_inc = !includes.is_empty();

    let emitting = |inc_d: usize, exc_d: usize, head_d: usize| -> bool {
        if head_d > 0 {
            return true;
        }
        if exc_d > 0 {
            return false;
        }
        !has_inc || inc_d > 0
    };

    let mut i = 0usize;
    while i < len {
        if bytes[i] != b'<' {
            let next = memchr::memchr(b'<', &bytes[i + 1..]).map_or(len, |p| i + 1 + p);
            if emitting(inc_depth, exc_depth, head_depth) {
                out.push_str(&html[i..next]);
            }
            if next == len {
                break;
            }
            i = next;
        }

        if bytes[i..].starts_with(b"<!--") {
            let end = memchr::memmem::find(&bytes[i + 4..], b"-->").map_or(len, |p| i + 4 + p + 3);
            if emitting(inc_depth, exc_depth, head_depth) {
                out.push_str(&html[i..end]);
            }
            i = end;
            continue;
        }
        if i + 1 >= len {
            if emitting(inc_depth, exc_depth, head_depth) {
                out.push('<');
            }
            break;
        }

        let is_close = bytes[i + 1] == b'/';
        let ns = if is_close { i + 2 } else { i + 1 };
        let mut ne = ns;
        while ne < len
            && (bytes[ne].is_ascii_alphanumeric() || bytes[ne] == b'-' || bytes[ne] == b':')
        {
            ne += 1;
        }
        if ne == ns || !bytes[ns].is_ascii_alphabetic() {
            // A literal '<' must not consume the next element.
            let end = if matches!(bytes[i + 1], b'!' | b'?') {
                (find_tag_end(bytes, i + 1) + 1).min(len)
            } else {
                i + 1
            };
            if emitting(inc_depth, exc_depth, head_depth) {
                out.push_str(&html[i..end]);
            }
            i = end;
            continue;
        }

        let tag = &html[ns..ne];
        let gt = find_tag_end(bytes, ne);
        let end = if gt < len { gt + 1 } else { len };
        let tag_slice = &html[i..end];

        let close_at = if is_close {
            stack.iter().rposition(|f| f.tag.eq_ignore_ascii_case(tag))
        } else if tag.eq_ignore_ascii_case("li") {
            // A new item ends its sibling, never an item in an enclosing list.
            stack
                .iter()
                .rposition(|f| {
                    ["li", "ul", "ol", "menu"]
                        .iter()
                        .any(|name| f.tag.eq_ignore_ascii_case(name))
                })
                .filter(|&pos| stack[pos].tag.eq_ignore_ascii_case("li"))
        } else {
            None
        };
        if let Some(pos) = close_at {
            while stack.len() > pos {
                if is_close && stack.len() == pos + 1 && emitting(inc_depth, exc_depth, head_depth)
                {
                    out.push_str(tag_slice);
                }
                let f = stack.pop().unwrap();
                inc_depth -= usize::from(f.inc);
                exc_depth -= usize::from(f.exc);
                head_depth -= usize::from(f.head);
            }
            states.truncate(pos * width);
        }
        if is_close {
            i = end;
            continue;
        }

        let is_void = is_void_tag(tag) || (gt > ne && bytes[gt - 1] == b'/');
        let (id_val, class_val) = if (need_id || need_class) && ne < gt {
            selector_attrs(&html[ne..gt], need_id, need_class)
        } else {
            (None, None)
        };

        let base = states.len();
        let (mut hit_inc, mut hit_exc) = (false, false);
        for (n, selector) in includes.iter().chain(&excludes).enumerate() {
            let parent = if base == 0 {
                State::default()
            } else {
                states[base - width + n]
            };
            let (state, hit) = selector.step(parent, tag, id_val, class_val);
            states.push(state);
            if n < includes.len() {
                hit_inc |= hit;
            } else {
                hit_exc |= hit;
            }
        }
        let hit_head = tag.eq_ignore_ascii_case("head");

        if is_void {
            states.truncate(base);
            if !hit_exc
                && (emitting(inc_depth, exc_depth, head_depth) || (hit_inc && exc_depth == 0))
            {
                out.push_str(tag_slice);
            }
            i = end;
            continue;
        }

        let pushed = stack.len() < MAX_DEPTH;
        if pushed {
            if hit_inc {
                inc_depth += 1;
            }
            if hit_exc {
                exc_depth += 1;
            }
            if hit_head {
                head_depth += 1;
            }
            stack.push(Frame {
                tag,
                inc: hit_inc,
                exc: hit_exc,
                head: hit_head,
            });
        } else {
            states.truncate(base);
        }
        if emitting(inc_depth, exc_depth, head_depth) {
            out.push_str(tag_slice);
        }
        i = end;

        // Skip raw-text elements safely until their closing tag.
        if let Some(pat) = ["</script", "</style", "</noscript", "</textarea", "</title"]
            .into_iter()
            .find(|p| tag.eq_ignore_ascii_case(&p[2..]))
        {
            let mut scan = i;
            let mut found_end = len;
            while let Some(rel_lt) = memchr::memchr(b'<', &bytes[scan..]) {
                let p = scan + rel_lt;
                if bytes
                    .get(p..p + pat.len())
                    .is_some_and(|s| s.eq_ignore_ascii_case(pat.as_bytes()))
                    && bytes
                        .get(p + pat.len())
                        .is_some_and(|b| b.is_ascii_whitespace() || matches!(b, b'>' | b'/'))
                {
                    found_end = p;
                    break;
                }
                scan = p + 1;
            }
            if emitting(inc_depth, exc_depth, head_depth) {
                out.push_str(&html[i..found_end]);
            }
            i = found_end;
        }
    }
    out
}

fn find_tag_end(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            return i;
        }
        i += 1;
    }
    bytes.len()
}

fn selector_attrs(attrs: &str, need_id: bool, need_class: bool) -> (Option<&str>, Option<&str>) {
    let (mut id, mut class) = (None, None);
    let bytes = attrs.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i == len {
            break;
        }
        let ks = i;
        while i < len && !bytes[i].is_ascii_whitespace() && !matches!(bytes[i], b'=' | b'/') {
            i += 1;
        }
        let key = &attrs[ks..i];
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len || bytes[i] != b'=' {
            continue;
        }
        i += 1;
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }
        let val = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let q = bytes[i];
            i += 1;
            let vs = i;
            while i < len && bytes[i] != q {
                i += 1;
            }
            let v = &attrs[vs..i];
            if i < len {
                i += 1;
            }
            v
        } else {
            let vs = i;
            while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                i += 1;
            }
            &attrs[vs..i]
        };
        if need_id && id.is_none() && key.eq_ignore_ascii_case("id") {
            id = Some(val);
        } else if need_class && class.is_none() && key.eq_ignore_ascii_case("class") {
            class = Some(val);
        }
        if (!need_id || id.is_some()) && (!need_class || class.is_some()) {
            break;
        }
    }
    (id, class)
}

fn is_void_tag(t: &str) -> bool {
    [
        "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param",
        "source", "track", "wbr",
    ]
    .iter()
    .any(|name| t.eq_ignore_ascii_case(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attributes_allow_trailing_space_and_require_whole_names() {
        let html = "<p >A</p><p xml:id=x :class='ad' >B</p><p CLASS=ad id=x >C</p>";
        assert_eq!(
            filter_html_tags(html, &[], &["#x".into(), ".ad".into()]),
            "<p >A</p><p xml:id=x :class='ad' >B</p>"
        );
        let item = "<p disabled ID='x' id=y Class='a b' class=c \t>OK</p>";
        assert_eq!(filter_html_tags(item, &["P#X.B".into()], &[]), item);
        assert!(filter_html_tags(item, &["#y".into(), ".c".into()], &[]).is_empty());
    }

    #[test]
    fn comparison_in_text_does_not_hide_following_tags() {
        let html = "<p>a < b <span>omit</span> 2<3<span>omit</span></p>";
        assert_eq!(
            filter_html_tags(html, &[], &["span".into()]),
            "<p>a < b  2<3</p>"
        );
    }

    #[test]
    fn implicit_items_restore_parent_selector_state() {
        let html = "<ul><li class=ad>Ad<ol><li>Nested</ol><b>More<LI>Keep<li class=ad>Last</ul>";
        assert_eq!(
            filter_html_tags(html, &[], &["ul > li.ad".into()]),
            "<ul><LI>Keep</ul>"
        );
        assert_eq!(
            filter_html_tags("<ol><li class=yes>One<li>Two</ol>", &["li.yes".into()], &[]),
            "<li class=yes>One"
        );
    }

    #[test]
    fn textarea_cannot_introduce_selector_matches() {
        let html = "<textarea></textareaX><li class=ad>Sample</textarea><li>Keep";
        assert_eq!(filter_html_tags(html, &[], &[".ad".into()]), html);
        assert_eq!(filter_html_tags(html, &["li".into()], &[]), "<li>Keep");
    }

    #[test]
    fn filters_include_and_exclude_while_keeping_head() {
        let html = r#"<html><head><title>T</title><meta charset="utf-8"/></head><body><nav>NAV</nav><article class="post"><p>KEEP<br/></p><img src="a.png"/><div id="ads">AD</div></article></body></html>"#;
        let out = filter_html_tags(html, &[".post".into()], &["#ads".into()]);
        assert!(out.contains("<title>T</title>"), "{out}");
        assert!(out.contains("KEEP"), "{out}");
        assert!(out.contains("a.png"), "{out}");
        assert!(!out.contains("NAV"), "{out}");
        assert!(!out.contains("AD"), "{out}");
    }
    #[test]
    fn raw_text_and_attributes_are_utf8_safe() {
        let html = "<script>a<éééééééééé</script><DIV é class='ad'>x</div><BR>ok";
        assert_eq!(
            filter_html_tags(html, &[], &["div.ad".into()]),
            "<script>a<éééééééééé</script><BR>ok"
        );
        assert_eq!(
            filter_html_tags("<SCRIPT>a<éééééééééé</script>ok", &[], &["script".into()]),
            "ok"
        );
    }

    #[test]
    fn compound_classes_require_every_class() {
        let html =
            r#"<p class="a">A</p><p class="b">B</p><p class="x b a">BOTH</p><p class="a">C</p>"#;
        assert_eq!(
            filter_html_tags(html, &[".a.b".into()], &[]),
            r#"<p class="x b a">BOTH</p>"#
        );
        let kept = filter_html_tags(html, &[], &["p.a.b".into()]);
        assert!(!kept.contains("BOTH") && kept.contains(">A<") && kept.contains(">B<"));
    }

    #[test]
    fn descendant_selectors_need_the_ancestor() {
        let html = "<ul>OUT</ul><nav>NAV<div><ul>IN</ul></div>TAIL</nav><ul>AFTER</ul>";
        assert_eq!(
            filter_html_tags(html, &["nav ul".into()], &[]),
            "<ul>IN</ul>"
        );
        assert_eq!(
            filter_html_tags(html, &[], &["nav ul".into()]),
            "<ul>OUT</ul><nav>NAV<div></div>TAIL</nav><ul>AFTER</ul>"
        );
        let html = r#"<main id="main"><br><p>YES</p></main><p>NO</p>"#;
        assert_eq!(
            filter_html_tags(html, &["#main p".into()], &[]),
            "<p>YES</p>"
        );
        let html = r#"<article><div class="ad">AD</div>TEXT</article><div class="ad">KEEP</div>"#;
        assert_eq!(
            filter_html_tags(html, &[], &["article .ad".into()]),
            r#"<article>TEXT</article><div class="ad">KEEP</div>"#
        );
    }

    #[test]
    fn child_combinator_does_not_degrade_to_descendant() {
        let html = "<nav><div><ul>DEEP</ul></div><ul>DIRECT</ul></nav>";
        for selector in ["nav > ul", "nav>ul"] {
            assert_eq!(
                filter_html_tags(html, &[selector.into()], &[]),
                "<ul>DIRECT</ul>"
            );
        }
        assert!(Selector::parse("> ul").is_none() && Selector::parse("nav >").is_none());
    }

    #[test]
    fn multibyte_selectors_and_byte_cap_are_safe() {
        let html = r#"<div class="記事 本文"><p id="é">読</p></div><p>x</p>"#;
        assert_eq!(
            filter_html_tags(html, &[".記事.本文 p#é".into()], &[]),
            r#"<p id="é">読</p>"#
        );
        let long = format!(".{}x", "é".repeat(255));
        assert_eq!(long.len(), MAX_SELECTOR_BYTES);
        assert!(Selector::parse(&long).is_some());
        assert!(Selector::parse(&format!("{long}é")).is_none());
    }
}
