use super::ParsedHtml;
use std::collections::HashMap;

fn quoted_end(s: &str) -> Option<usize> {
    let mut escape = false;
    for (i, b) in s.bytes().enumerate().skip(1) {
        if escape {
            escape = false;
            continue;
        }
        match b {
            b'"' => return Some(i + 1),
            b'\\' => escape = true,
            _ => {}
        }
    }
    None
}

// Keep object members as slices so unrelated JSON-LD payloads stay borrowed.
fn value(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    let end = match s.as_bytes().first()? {
        b'"' => quoted_end(s)?,
        b'[' | b'{' => {
            let mut depth = 1;
            let mut i = 1;
            while depth > 0 {
                match s.as_bytes().get(i)? {
                    b'"' => {
                        i += quoted_end(&s[i..])?;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => depth -= 1,
                    _ => {}
                }
                i += 1;
            }
            i
        }
        _ => s.find([',', '}', ']']).unwrap_or(s.len()),
    };
    (end > 0).then(|| s.split_at(end))
}

fn members(s: &str) -> impl Iterator<Item = (&str, &str)> {
    let object = s.starts_with('{');
    let mut rest = if object || s.starts_with('[') {
        &s[1..]
    } else {
        ""
    };
    std::iter::from_fn(move || {
        rest = rest.trim_start();
        if rest.is_empty() || rest.starts_with(['}', ']']) {
            return None;
        }
        let key = if object {
            let (key, tail) = value(rest)?;
            rest = tail.trim_start().strip_prefix(':')?;
            key.strip_prefix('"')?.strip_suffix('"')?
        } else {
            ""
        };
        let (item, tail) = value(rest)?;
        rest = tail.trim_start().strip_prefix(',').unwrap_or("");
        Some((key, item.trim_end()))
    })
}
fn values(s: &str) -> impl Iterator<Item = &str> {
    let array = s.starts_with('[');
    (!array)
        .then_some(s)
        .into_iter()
        .chain(members(if array { s } else { "" }).map(|(_, v)| v))
}
fn get<'a>(s: &'a str, key: &str) -> &'a str {
    members(s).find(|&(k, _)| k == key).map_or("", |(_, v)| v)
}
fn string(s: &str) -> &str {
    s.strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or("")
}

fn decode(raw: &str) -> String {
    let mut s = string(raw);
    let mut out = String::new();
    while let Some(i) = s.find('\\') {
        out.push_str(&s[..i]);
        s = &s[i + 1..];
        let Some(c) = s.chars().next() else { break };
        s = &s[c.len_utf8()..];
        out.push(match c {
            'b' => '\u{8}',
            'f' => '\u{c}',
            't' => '\t',
            'r' => '\r',
            'n' => '\n',
            'u' => {
                let Some(mut code) = s.get(..4).and_then(|v| u32::from_str_radix(v, 16).ok())
                else {
                    continue;
                };
                s = &s[4..];
                if (0xd800..=0xdbff).contains(&code)
                    && let Some(low) = s
                        .strip_prefix("\\u")
                        .and_then(|v| v.get(..4))
                        .and_then(|v| u32::from_str_radix(v, 16).ok())
                        .filter(|v| (0xdc00..=0xdfff).contains(v))
                {
                    code = 0x10000 + (code - 0xd800) * 1024 + low - 0xdc00;
                    s = &s[6..];
                }
                char::from_u32(code).unwrap_or('\u{fffd}')
            }
            c => c,
        });
    }
    out.push_str(s);
    out
}
fn clean(raw: &str) -> String {
    let text = decode(raw);
    let mut out = String::new();
    let mut s = text.as_str();
    while let Some(i) = s.find(['<', '&']) {
        out.push_str(&s[..i]);
        let b = s.as_bytes()[i];
        s = &s[i + 1..];
        if b == b'&' {
            let used = super::entity(s, false, &mut out);
            if used == 0 {
                out.push('&')
            }
            s = &s[used..];
        } else if let Some((_, tail)) = s.split_once('>') {
            s = tail;
        } else {
            out.push('<')
        }
    }
    out.push_str(s);
    super::collapse_ws(&out)
}
fn rank(kind: &str) -> u8 {
    let kind = kind.rsplit('/').next().unwrap_or("");
    if kind.ends_with("Article") || kind.ends_with("Posting") || kind == "Report" {
        return 3;
    }
    match kind {
        "Product"
        | "ProductGroup"
        | "Recipe"
        | "Course"
        | "Event"
        | "Book"
        | "Movie"
        | "Dataset"
        | "QAPage"
        | "Question"
        | "HowTo"
        | "VideoObject"
        | "SoftwareApplication"
        | "SoftwareSourceCode" => 2,
        "WebPage" | "CollectionPage" | "ItemPage" | "FAQPage" | "AboutPage" | "ProfilePage" => 1,
        _ => 0,
    }
}
fn title(s: &str) -> &str {
    let v = get(s, "headline");
    if v.is_empty() { get(s, "name") } else { v }
}
pub(super) fn enrich(doc: &mut ParsedHtml, has_og_title: bool) {
    let mut ids = HashMap::new();
    let mut best = 0;
    let mut chosen = "";
    let mut ambiguous = false;
    let mut stack = Vec::new();
    let mut previous = None;
    for json in &doc.json_ld {
        if previous == Some(json) {
            continue;
        }
        previous = Some(json);
        stack.push((json.trim(), 0));
        while let Some((item, depth)) = stack.pop() {
            if depth > 3 {
                continue;
            }
            if item.starts_with('[') && item.ends_with(']') {
                stack.extend(members(item).map(|(_, v)| (v, depth + 1)));
                continue;
            }
            if !item.starts_with('{') || !item.ends_with('}') {
                continue;
            }
            let mut score = 0;
            for (k, v) in members(item) {
                match k {
                    "@graph" | "mainEntity" => stack.push((v, depth + 1)),
                    "@id" if !string(v).is_empty() => {
                        ids.insert(string(v), item);
                    }
                    "@type" => {
                        for t in values(v) {
                            let ty = string(t);
                            if ty == "WebSite" && doc.site_name.is_empty() {
                                doc.site_name = clean(get(item, "name"))
                            }
                            score = score.max(rank(ty));
                        }
                    }
                    _ => {}
                }
            }
            if score > best {
                chosen = item;
                best = score;
                ambiguous = false
            } else if score != 0 && score == best && title(item) != title(chosen) {
                ambiguous = true
            }
        }
    }
    if ambiguous || best == 0 {
        return;
    }
    let names = |obj: &str| {
        let mut names = Vec::new();
        for person in values(obj) {
            let id = string(get(person, "@id"));
            let who = ids.get(id).copied().unwrap_or(person);
            let name = clean(if who.starts_with('"') {
                who
            } else {
                get(who, "name")
            });
            let name = name.trim_matches(|c: char| c.is_whitespace() || matches!(c, ',' | ';'));
            if !name.is_empty() && !name.contains("://") && !names.iter().any(|n| n == name) {
                names.push(name.to_owned())
            }
        }
        names.join(", ")
    };
    let headline = clean(get(chosen, "headline"));
    if !has_og_title && !headline.is_empty() {
        doc.title = headline
    }
    if doc.title.is_empty() {
        doc.title = clean(get(chosen, "name"))
    }
    if doc.description.is_empty() {
        doc.description = clean(get(chosen, "description"))
    }
    let authors = names(get(chosen, "author"));
    if !authors.is_empty() {
        doc.author = authors
    }
    if doc.site_name.is_empty() {
        doc.site_name = names(get(chosen, "publisher"))
    }
    for (key, dst) in [
        ("datePublished", &mut doc.published),
        ("dateModified", &mut doc.modified),
    ] {
        let date = string(get(chosen, key));
        if date.len() >= 4 && date.bytes().take(4).all(|b| b.is_ascii_digit()) {
            *dst = date.to_owned()
        }
    }
    if doc.image.is_empty() {
        for image in values(get(chosen, "image")) {
            let raw = if image.starts_with('{') {
                get(image, "url")
            } else {
                image
            };
            let url = decode(raw);
            if super::render::safe_url(&url) {
                doc.image = url;
                break;
            }
        }
    }
}

pub(super) fn product_description(doc: &ParsedHtml) -> Option<String> {
    let mut found = None;
    for json in &doc.json_ld {
        let mut kind = "";
        let mut description = "";
        for (k, v) in members(json) {
            match k {
                "@type" => kind = string(v),
                "description" => description = v,
                _ => {}
            }
        }
        if kind == "Product" && !description.is_empty() {
            if found.is_some() {
                return None;
            }
            found = Some(clean(description));
        }
    }
    found
}
