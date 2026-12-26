//! Linear-time zero-DOM HTML tag/class/id filter for `includeTags` / `excludeTags`.
//! Preserves `<head>` metadata so titles, canonical URLs, and JSON-LD remain intact.

const MAX_DEPTH: usize = 512;

#[derive(Debug, Clone)]
struct Selector {
    tag: Option<String>,
    class: Option<String>,
    id: Option<String>,
}

impl Selector {
    fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim().to_ascii_lowercase();
        if s.is_empty() || s.len() > 128 {
            return None;
        }
        let (mut tag, mut class, mut id) = (None, None, None);
        let mut rest = s.as_str();
        while !rest.is_empty() {
            if let Some(after) = rest.strip_prefix('.') {
                let end = after.find(['.', '#', ' ', '>']).unwrap_or(after.len());
                if end > 0 {
                    class = Some(after[..end].to_string());
                }
                rest = &after[end..];
            } else if let Some(after) = rest.strip_prefix('#') {
                let end = after.find(['.', '#', ' ', '>']).unwrap_or(after.len());
                if end > 0 {
                    id = Some(after[..end].to_string());
                }
                rest = &after[end..];
            } else {
                let end = rest.find(['.', '#', ' ', '>']).unwrap_or(rest.len());
                if end > 0 {
                    tag = Some(rest[..end].to_string());
                }
                rest = &rest[end..];
                if rest.starts_with(' ') || rest.starts_with('>') {
                    break;
                }
            }
        }
        (tag.is_some() || class.is_some() || id.is_some()).then_some(Self { tag, class, id })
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
        if let Some(want_cls) = &self.class
            && !class_val.is_some_and(|v| {
                v.split_ascii_whitespace()
                    .any(|c| c.eq_ignore_ascii_case(want_cls))
            })
        {
            return false;
        }
        true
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
        let Some(rel) = bytes[i..].iter().position(|&b| b == b'<') else {
            if emitting(inc_depth, exc_depth, head_depth) {
                out.push_str(&html[i..]);
            }
            break;
        };
        if rel > 0 && emitting(inc_depth, exc_depth, head_depth) {
            out.push_str(&html[i..i + rel]);
        }
        i += rel;

        if bytes[i..].starts_with(b"<!--") {
            let end = bytes[i + 4..]
                .windows(3)
                .position(|w| w == b"-->")
                .map_or(len, |p| i + 4 + p + 3);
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
        if ne == ns {
            // Doctype or lone `<`
            let gt = find_tag_end(bytes, i + 1);
            let end = if gt < len { gt + 1 } else { len };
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

        if is_close {
            let was_emitting = emitting(inc_depth, exc_depth, head_depth);
            let mut matched = false;
            if let Some(pos) = stack.iter().rposition(|f| f.tag.eq_ignore_ascii_case(tag)) {
                matched = true;
                while stack.len() > pos {
                    let f = stack.pop().unwrap();
                    if f.inc {
                        inc_depth = inc_depth.saturating_sub(1);
                    }
                    if f.exc {
                        exc_depth = exc_depth.saturating_sub(1);
                    }
                    if f.head {
                        head_depth = head_depth.saturating_sub(1);
                    }
                }
            }
            if matched && was_emitting {
                out.push_str(tag_slice);
            }
            i = end;
            continue;
        }

        let is_void = is_void_tag(tag) || (gt > ne && bytes[gt - 1] == b'/');
        let attr_str = &html[ne..gt.min(len)];
        let id_val = extract_attr(attr_str, "id");
        let class_val = extract_attr(attr_str, "class");

        let hit_inc = includes.iter().any(|s| s.matches(tag, id_val, class_val));
        let hit_exc = excludes.iter().any(|s| s.matches(tag, id_val, class_val));
        let hit_head = tag.eq_ignore_ascii_case("head");

        if is_void {
            if !hit_exc && (emitting(inc_depth, exc_depth, head_depth) || hit_inc) {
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
        }
        if emitting(inc_depth, exc_depth, head_depth) {
            out.push_str(tag_slice);
        }
        i = end;

        // Skip raw-text elements safely until their closing tag.
        if let Some(pat) = ["</script", "</style", "</noscript"]
            .into_iter()
            .find(|p| tag.eq_ignore_ascii_case(&p[2..]))
        {
            let mut scan = i;
            let mut found_end = len;
            while let Some(rel_lt) = bytes[scan..].iter().position(|&b| b == b'<') {
                let p = scan + rel_lt;
                if bytes
                    .get(p..p + pat.len())
                    .is_some_and(|s| s.eq_ignore_ascii_case(pat.as_bytes()))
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

fn extract_attr<'a>(attrs: &'a str, name: &str) -> Option<&'a str> {
    let bytes = attrs.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let ks = i;
        while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-' || bytes[i] == b'_')
        {
            i += 1;
        }
        let key = &attrs[ks..i];
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len || bytes[i] != b'=' {
            if i == ks {
                i += attrs[i..].chars().next().unwrap().len_utf8();
            }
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
        if key.eq_ignore_ascii_case(name) {
            return Some(val);
        }
    }
    None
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
}
