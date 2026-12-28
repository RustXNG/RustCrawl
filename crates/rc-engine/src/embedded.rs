//! Embedded structured-data extraction: JSON-LD, React Flight, Next/Nuxt
//! state, framesets, framework data URLs, and RSS/Atom feeds.

use std::borrow::Cow;
use std::collections::HashSet;

use memchr::{memchr, memchr_iter, memchr2, memmem};
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use serde_json::Value;
use url::Url;

#[derive(Debug, Default)]
pub struct EmbeddedExtraction {
    pub title: String,
    pub html: String,
    pub source: &'static str,
}

const PROSE_MIN_CHARS: usize = 120;
const MAX_HTML_CHARS: usize = 512 * 1024;
/// Caps recursive JSON walkers so hostile nesting cannot exhaust the stack.
const MAX_JSON_DEPTH: usize = 64;

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

/// Escapes XML text from raw feed/markup content before embedding.
fn xml_escape(s: &str) -> String {
    html_escape(s)
}

fn push_xml_text(out: &mut String, event: &Event) {
    match event {
        Event::Text(e) => out.push_str(&e.xml10_content()),
        Event::CData(e) => out.push_str(e.as_ref()),
        Event::GeneralRef(e) => match &**e {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ => {
                if let Some(c) = e.resolve_char_ref().ok().flatten() {
                    out.push(c);
                }
            }
        },
        _ => {}
    }
}

fn local_name(e: &BytesStart) -> String {
    e.local_name().as_ref().to_string()
}

fn end_name(e: &quick_xml::events::BytesEnd) -> String {
    let qname = e.name();
    let name = qname.as_ref();
    name.rsplit(':').next().unwrap_or(name).to_string()
}

fn attr_by_local(e: &BytesStart, local: &str) -> Option<String> {
    e.attributes()
        .flatten()
        .find(|a| a.key.local_name().as_ref() == local)
        .map(|a| a.value.clone().into_owned())
}

fn is_string(v: &Value) -> Option<&str> {
    v.as_str()
}

fn trim_newlines(s: &str) -> String {
    s.replace("\r\n", "\n")
}

// ---------------------------------------------------------------------------
// Linear markup scanning
// ---------------------------------------------------------------------------

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn word_before(s: &str, at: usize) -> bool {
    s[..at].chars().next_back().is_some_and(is_word)
}

pub(crate) fn word_after(s: &str, at: usize) -> bool {
    s[at..].chars().next().is_some_and(is_word)
}

fn skip_ws(s: &str, at: usize) -> usize {
    s.len() - s[at..].trim_start().len()
}

pub(crate) fn starts_ci(s: &str, at: usize, literal: &str) -> bool {
    s.as_bytes()
        .get(at..at + literal.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(literal.as_bytes()))
}

/// Skips whitespace, then consumes `byte`.
fn eat(s: &str, at: usize, byte: u8) -> Option<usize> {
    let at = skip_ws(s, at);
    (s.as_bytes().get(at) == Some(&byte)).then_some(at + 1)
}

/// Parses `= "value"` with either quote; returns the value and the end offset.
fn quoted_value(s: &str, at: usize) -> Option<(&str, usize)> {
    let at = skip_ws(s, eat(s, at, b'=')?);
    let quote = *s.as_bytes().get(at).filter(|b| matches!(b, b'"' | b'\''))?;
    let end = at + 1 + memchr(quote, &s.as_bytes()[at + 1..])?;
    Some((&s[at + 1..end], end + 1))
}

/// Finds `</name\s*>` starting in `from..until` for any of `names`.
///
/// `loose` also allows whitespace around the slash.
pub(crate) fn closing_tag(
    s: &str,
    from: usize,
    until: usize,
    names: &[&str],
    loose: bool,
) -> Option<(usize, usize)> {
    let bytes = s.as_bytes();
    memchr_iter(b'<', &bytes[from..until]).find_map(|i| {
        let start = from + i;
        let mut at = if loose {
            skip_ws(s, start + 1)
        } else {
            start + 1
        };
        if bytes.get(at) != Some(&b'/') {
            return None;
        }
        at = if loose { skip_ws(s, at + 1) } else { at + 1 };
        let name = names.iter().find(|name| starts_ci(s, at, name))?;
        eat(s, at + name.len(), b'>').map(|end| (start, end))
    })
}

/// Memoized forward search, so repeated probes stay linear on hostile input.
struct Forward<F> {
    find: F,
    len: usize,
    last: Option<(usize, Option<(usize, usize)>)>,
}

impl<F: Fn(usize, usize) -> Option<(usize, usize)>> Forward<F> {
    fn new(len: usize, find: F) -> Self {
        Self {
            find,
            len,
            last: None,
        }
    }

    /// Returns the first match starting at or after `from`.
    fn at(&mut self, from: usize) -> Option<(usize, usize)> {
        let hit = match self.last {
            Some((seen, hit)) if from >= seen && hit.is_none_or(|(start, _)| from <= start) => {
                return hit;
            }
            Some((seen, hit)) if from < seen => (self.find)(from, seen).or(hit),
            _ => (self.find)(from, self.len),
        };
        self.last = Some((from, hit));
        hit
    }
}

/// Collects the text surviving removals; allocates only on the first cut.
struct Kept<'a> {
    src: &'a str,
    out: Option<String>,
    from: usize,
}

impl<'a> Kept<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            out: None,
            from: 0,
        }
    }

    fn cut(&mut self, start: usize, end: usize) {
        self.out
            .get_or_insert_with(|| String::with_capacity(self.src.len()))
            .push_str(&self.src[self.from..start]);
        self.from = end;
    }

    fn finish(self) -> Option<String> {
        self.out.map(|mut out| {
            out.push_str(&self.src[self.from..]);
            out
        })
    }
}

// ---------------------------------------------------------------------------
// JSON-LD
// ---------------------------------------------------------------------------

/// Renders recognized JSON-LD blocks to semantic HTML.
///
/// With `sparse`, long bodies (article bodies, instructions) are omitted and
/// only titles and key metadata are emitted.
pub fn extract_json_ld_to_html(
    json_ld_list: &[String],
    sparse: bool,
) -> Option<EmbeddedExtraction> {
    for raw in json_ld_list {
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw.trim()) else {
            continue;
        };
        let types = json_ld_types(&map);
        if types.is_empty() {
            continue;
        }
        for ty in &types {
            let rendered = match ty.as_str() {
                "Article" | "NewsArticle" | "BlogPosting" | "ScholarlyArticle" | "TechArticle"
                | "SocialMediaPosting" => render_json_ld_article(&map, sparse),
                "FAQPage" => render_json_ld_faq(&map),
                "Product" => render_json_ld_product(&map, sparse),
                "Recipe" => render_json_ld_recipe(&map, sparse),
                "HowTo" => render_json_ld_howto(&map, sparse),
                "Event" => render_json_ld_event(&map, sparse),
                "ItemList" => render_json_ld_itemlist(&map),
                _ => None,
            };
            if let Some((title, html)) = rendered {
                return Some(EmbeddedExtraction {
                    title,
                    html,
                    source: "json-ld",
                });
            }
        }
    }
    None
}

fn json_ld_types(map: &serde_json::Map<String, Value>) -> Vec<String> {
    match map.get("@type") {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect(),
        _ => Vec::new(),
    }
}

fn str_field(map: &serde_json::Map<String, Value>, key: &str) -> String {
    match map.get(key) {
        Some(Value::String(s)) => s.trim().to_string(),
        _ => String::new(),
    }
}

fn render_json_ld_article(
    map: &serde_json::Map<String, Value>,
    sparse: bool,
) -> Option<(String, String)> {
    let headline = {
        let h = str_field(map, "headline");
        if h.is_empty() {
            str_field(map, "name")
        } else {
            h
        }
    };
    if headline.is_empty() {
        return None;
    }
    let mut html = String::from("<article>");
    html.push_str(&format!("<h1>{}</h1>", html_escape(&headline)));
    let description = str_field(map, "description");
    if !description.is_empty() {
        html.push_str(&format!("<p><em>{}</em></p>", html_escape(&description)));
    }
    let body = str_field(map, "articleBody");
    if !sparse && !body.is_empty() {
        for para in trim_newlines(&body).split("\n\n") {
            let clean = para.trim();
            if !clean.is_empty() {
                html.push_str(&format!("<p>{}</p>", html_escape(clean)));
            }
        }
    }
    if let Some(Value::String(date)) = map.get("datePublished") {
        html.push_str(&format!("<time>{}</time>", html_escape(date)));
    }
    html.push_str("</article>");
    Some((headline, html))
}

fn render_json_ld_faq(map: &serde_json::Map<String, Value>) -> Option<(String, String)> {
    let Some(Value::Array(questions)) = map.get("mainEntity") else {
        return None;
    };
    let mut html = String::from("<section class=\"faq\">");
    let mut count = 0;
    for q in questions {
        let Some(qmap) = q.as_object() else {
            continue;
        };
        let question = str_field(qmap, "name");
        if question.is_empty() {
            continue;
        }
        let answer = match qmap.get("acceptedAnswer") {
            Some(Value::Object(a)) => str_field(a, "text"),
            _ => String::new(),
        };
        html.push_str(&format!(
            "<h3>{}</h3><p>{}</p>",
            html_escape(&question),
            html_escape(&answer)
        ));
        count += 1;
    }
    if count == 0 {
        return None;
    }
    html.push_str("</section>");
    Some(("FAQ".into(), html))
}

fn offers_of(map: &serde_json::Map<String, Value>) -> Vec<&serde_json::Map<String, Value>> {
    let mut out = Vec::new();
    match map.get("offers") {
        Some(Value::Object(o)) => out.push(o),
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(o) = item.as_object() {
                    out.push(o);
                }
            }
        }
        _ => {}
    }
    out
}

fn render_json_ld_product(
    map: &serde_json::Map<String, Value>,
    sparse: bool,
) -> Option<(String, String)> {
    let name = str_field(map, "name");
    if name.is_empty() {
        return None;
    }
    let mut html = String::from("<div class=\"product\">");
    html.push_str(&format!("<h2>{}</h2>", html_escape(&name)));
    let description = str_field(map, "description");
    if !description.is_empty() {
        html.push_str(&format!("<p>{}</p>", html_escape(&description)));
    }
    for offer in offers_of(map) {
        let price = {
            let p = str_field(offer, "price");
            if p.is_empty() {
                str_field(offer, "lowPrice")
            } else {
                p
            }
        };
        let currency = str_field(offer, "priceCurrency");
        if !price.is_empty() {
            let url = str_field(offer, "url");
            let link = if url.is_empty() || !safe_url(&url) {
                html_escape(&price)
            } else {
                format!(
                    "<a href=\"{}\">{}</a>",
                    html_escape(&url),
                    html_escape(&price)
                )
            };
            html.push_str(&format!(
                "<p class=\"price\">{} {}</p>",
                link,
                html_escape(&currency)
            ));
        }
        if !sparse {
            let seller = str_field(offer, "seller");
            if !seller.is_empty() {
                html.push_str(&format!("<p class=\"seller\">{}</p>", html_escape(&seller)));
            }
        }
    }
    html.push_str("</div>");
    Some((name, html))
}

fn instruction_texts(v: &Value) -> Vec<String> {
    let mut out = Vec::new();
    collect_instruction_texts(v, &mut out, 0);
    out
}

fn collect_instruction_texts(v: &Value, out: &mut Vec<String>, depth: usize) {
    if depth > MAX_JSON_DEPTH {
        return;
    }
    match v {
        Value::String(s) => out.push(s.clone()),
        Value::Array(items) => {
            for item in items {
                collect_instruction_texts(item, out, depth + 1);
            }
        }
        Value::Object(map) => {
            if let Some(text) = map.get("text") {
                collect_instruction_texts(text, out, depth + 1);
            } else if let Some(name) = map.get("name") {
                collect_instruction_texts(name, out, depth + 1);
            } else if let Some(item_list) = map.get("itemListElement") {
                collect_instruction_texts(item_list, out, depth + 1);
            }
        }
        _ => {}
    }
}

fn render_json_ld_recipe(
    map: &serde_json::Map<String, Value>,
    sparse: bool,
) -> Option<(String, String)> {
    let name = str_field(map, "name");
    if name.is_empty() {
        return None;
    }
    let mut html = String::from("<article class=\"recipe\">");
    html.push_str(&format!("<h2>{}</h2>", html_escape(&name)));
    let description = str_field(map, "description");
    if !description.is_empty() {
        html.push_str(&format!("<p>{}</p>", html_escape(&description)));
    }
    if let Some(Value::Array(ingredients)) = map.get("recipeIngredient")
        && !ingredients.is_empty()
    {
        html.push_str("<h3>Ingredients</h3><ul>");
        for ingredient in ingredients {
            if let Some(text) = is_string(ingredient) {
                html.push_str(&format!("<li>{}</li>", html_escape(text)));
            }
        }
        html.push_str("</ul>");
    }
    if !sparse && let Some(steps) = map.get("recipeInstructions") {
        let texts = instruction_texts(steps);
        if !texts.is_empty() {
            html.push_str("<h3>Instructions</h3><ol>");
            for step in texts {
                if !step.trim().is_empty() {
                    html.push_str(&format!("<li>{}</li>", html_escape(step.trim())));
                }
            }
            html.push_str("</ol>");
        }
    }
    html.push_str("</article>");
    Some((name, html))
}

fn render_json_ld_howto(
    map: &serde_json::Map<String, Value>,
    sparse: bool,
) -> Option<(String, String)> {
    let name = str_field(map, "name");
    if name.is_empty() {
        return None;
    }
    let mut html = String::from("<article class=\"howto\">");
    html.push_str(&format!("<h2>{}</h2>", html_escape(&name)));
    if !sparse {
        let texts = map.get("step").map(instruction_texts).unwrap_or_default();
        if !texts.is_empty() {
            html.push_str("<ol>");
            for step in texts {
                if !step.trim().is_empty() {
                    html.push_str(&format!("<li>{}</li>", html_escape(step.trim())));
                }
            }
            html.push_str("</ol>");
        }
    }
    html.push_str("</article>");
    Some((name, html))
}

fn render_json_ld_event(
    map: &serde_json::Map<String, Value>,
    _sparse: bool,
) -> Option<(String, String)> {
    let name = str_field(map, "name");
    if name.is_empty() {
        return None;
    }
    let mut html = String::from("<div class=\"event\">");
    html.push_str(&format!("<h2>{}</h2>", html_escape(&name)));
    let start = str_field(map, "startDate");
    if !start.is_empty() {
        html.push_str(&format!("<time>{}</time>", html_escape(&start)));
    }
    let location = match map.get("location") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Object(o)) => str_field(o, "name"),
        _ => String::new(),
    };
    if !location.is_empty() {
        html.push_str(&format!(
            "<p class=\"location\">{}</p>",
            html_escape(&location)
        ));
    }
    let description = str_field(map, "description");
    if !description.is_empty() {
        html.push_str(&format!("<p>{}</p>", html_escape(&description)));
    }
    html.push_str("</div>");
    Some((name, html))
}

fn render_json_ld_itemlist(map: &serde_json::Map<String, Value>) -> Option<(String, String)> {
    let Some(Value::Array(items)) = map.get("itemListElement") else {
        return None;
    };
    let mut html = String::from("<ol class=\"item-list\">");
    let mut count = 0;
    for item in items {
        let (name, url) = match item {
            Value::String(s) => (s.clone(), None),
            Value::Object(o) => {
                let mut url: Option<String> = None;
                let mut text = match o.get("item") {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Object(io)) => {
                        url = (!str_field(io, "url").is_empty()).then(|| str_field(io, "url"));
                        str_field(io, "name")
                    }
                    _ => String::new(),
                };
                if text.is_empty() {
                    text = str_field(o, "name");
                }
                if url.is_none() && !str_field(o, "url").is_empty() {
                    url = Some(str_field(o, "url"));
                }
                (text, url)
            }
            _ => continue,
        };
        if name.trim().is_empty() {
            continue;
        }
        match url {
            Some(u) if !u.is_empty() && safe_url(&u) => html.push_str(&format!(
                "<li><a href=\"{}\">{}</a></li>",
                html_escape(&u),
                html_escape(name.trim())
            )),
            _ => html.push_str(&format!("<li>{}</li>", html_escape(name.trim()))),
        }
        count += 1;
    }
    if count == 0 {
        return None;
    }
    html.push_str("</ol>");
    Some(("List".into(), html))
}

// ---------------------------------------------------------------------------
// React Server Components (Next.js App Router flight data)
// ---------------------------------------------------------------------------

/// Appends the unescaped body of a quoted JavaScript string literal.
fn unescape_js_into(literal: &str, out: &mut String) {
    let mut chars = literal.chars();
    // Skip the opening quote.
    chars.next();
    let mut rest = chars.as_str();
    loop {
        let bytes = rest.as_bytes();
        let Some(i) = memchr::memchr3(b'\\', b'"', b'\'', bytes) else {
            out.push_str(rest);
            return;
        };
        out.push_str(&rest[..i]);
        if bytes[i] != b'\\' {
            return;
        }
        let mut chars = rest[i + 1..].chars();
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('b') => out.push('\u{8}'),
            Some('f') => out.push('\u{c}'),
            Some('0') => out.push('\0'),
            Some('u') => {
                if let Some(cp) = take_hex(&mut chars, 4) {
                    if (0xD800..0xDC00).contains(&cp) {
                        // Surrogate pair: \uXXXX\uXXXX.
                        if chars.next() == Some('\\')
                            && chars.next() == Some('u')
                            && let Some(low) = take_hex(&mut chars, 4)
                        {
                            let combined = (0x10000 + ((cp - 0xD800) << 10))
                                .wrapping_add(low.wrapping_sub(0xDC00));
                            out.extend(char::from_u32(combined));
                        }
                    } else {
                        out.extend(char::from_u32(cp));
                    }
                }
            }
            Some('x') => out.extend(take_hex(&mut chars, 2).map(|byte| char::from(byte as u8))),
            Some(other) => out.push(other),
            None => {}
        }
        rest = chars.as_str();
    }
}

/// Consumes up to `digits` characters and parses them as hexadecimal.
fn take_hex(chars: &mut std::str::Chars<'_>, digits: usize) -> Option<u32> {
    let rest = chars.as_str();
    for _ in 0..digits {
        chars.next();
    }
    u32::from_str_radix(&rest[..rest.len() - chars.as_str().len()], 16).ok()
}

const FLIGHT_TAGS: &[&str] = &[
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "p",
    "a",
    "ul",
    "ol",
    "li",
    "blockquote",
    "code",
    "pre",
    "strong",
    "em",
    "table",
    "thead",
    "tbody",
    "tr",
    "td",
    "th",
    "section",
    "article",
    "header",
    "span",
    "br",
    "img",
];

/// Parses `[1,"..."])` after a flight push; returns the literal and end offset.
fn flight_push_args(s: &str, at: usize) -> Option<(&str, usize)> {
    let at = eat(s, eat(s, eat(s, at, b'[')?, b'1')?, b',')?;
    let open = skip_ws(s, at);
    let bytes = s.as_bytes();
    if bytes.get(open) != Some(&b'"') {
        return None;
    }
    let mut close = open + 1;
    loop {
        close += memchr2(b'"', b'\\', bytes.get(close..)?)?;
        if bytes[close] == b'"' {
            break;
        }
        // A backslash cannot continue the literal onto a new line.
        if *bytes.get(close + 1)? == b'\n' {
            return None;
        }
        close += 2;
    }
    let end = eat(s, eat(s, close + 1, b']')?, b')')?;
    Some((&s[open..=close], end))
}

/// Decodes `self.__next_f.push([1,"..."])` chunks and renders the flight tree.
pub fn extract_rsc_flight_to_html(raw_html: &str) -> Option<EmbeddedExtraction> {
    const PUSH: &str = "self.__next_f.push(";
    let finder = memmem::Finder::new(PUSH);
    let mut flight = String::new();
    let mut pos = 0;
    while let Some(i) = finder.find(&raw_html.as_bytes()[pos..]) {
        let start = pos + i;
        match flight_push_args(raw_html, start + PUSH.len()) {
            Some((literal, end)) => {
                unescape_js_into(literal, &mut flight);
                pos = end;
            }
            None => pos = start + 1,
        }
    }
    if flight.is_empty() {
        return None;
    }
    let mut out = String::new();
    let mut title = String::new();
    for payload in json_values_in(&flight) {
        render_flight_value(&payload, &mut out, &mut title, 0);
    }
    if out.trim().is_empty() {
        return None;
    }
    Some(EmbeddedExtraction {
        title,
        html: out,
        source: "rsc-flight",
    })
}

/// Extracts top-level JSON values from mixed text such as flight payloads.
fn json_values_in(text: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'{' | b'[' => {
                let mut depth = 0i32;
                let mut in_string = false;
                let mut escaped = false;
                let start = i;
                while i < bytes.len() {
                    let b = bytes[i];
                    i += 1;
                    if in_string {
                        if escaped {
                            escaped = false;
                        } else if b == b'\\' {
                            escaped = true;
                        } else if b == b'"' {
                            in_string = false;
                        }
                        continue;
                    }
                    match b {
                        b'"' => in_string = true,
                        b'{' | b'[' => depth += 1,
                        b'}' | b']' => {
                            depth -= 1;
                            if depth == 0 {
                                if let Ok(value) =
                                    serde_json::from_str::<'_, Value>(&text[start..i])
                                {
                                    out.push(value);
                                }
                                break;
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => i += 1,
        }
    }
    out
}

fn flight_props(items: &[Value]) -> Option<&serde_json::Map<String, Value>> {
    items.get(2).and_then(|v| v.as_object())
}

fn flight_child_start(items: &[Value]) -> usize {
    if items.get(2).map(|v| v.is_object()).unwrap_or(false) {
        3
    } else {
        2
    }
}

fn render_flight_value(v: &Value, out: &mut String, title: &mut String, depth: usize) {
    if depth > 32 || out.len() > MAX_HTML_CHARS {
        return;
    }
    match v {
        Value::Array(items) => {
            if is_flight_element(items) {
                render_flight_element(items, out, title, depth);
            } else {
                for item in items {
                    render_flight_value(item, out, title, depth + 1);
                }
            }
        }
        Value::Object(map) => {
            for (key, value) in map {
                if matches!(key.as_str(), "children" | "content") {
                    render_flight_value(value, out, title, depth + 1);
                }
            }
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return;
            }
            // Skip flight-internal reference strings like "$L123".
            if trimmed.starts_with('$') {
                return;
            }
            if trimmed.contains("\n\n") {
                for para in trimmed.split("\n\n") {
                    let clean = para.trim();
                    if !clean.is_empty() {
                        out.push_str(&format!("<p>{}</p>", html_escape(clean)));
                    }
                }
            } else {
                out.push_str(&format!("<p>{}</p>", html_escape(trimmed)));
            }
        }
        _ => {}
    }
}

fn is_flight_element(items: &[Value]) -> bool {
    items.len() >= 3
        && matches!(items.first(), Some(Value::String(s)) if s.starts_with('$'))
        && matches!(items.get(1), Some(Value::String(tag)) if FLIGHT_TAGS.contains(&tag.as_str()))
}

fn render_flight_element(items: &[Value], out: &mut String, title: &mut String, depth: usize) {
    let tag = items[1].as_str().unwrap_or("");
    let props = flight_props(items);
    let attrs = props
        .map(|p| {
            let mut a = String::new();
            if let Some(Value::String(href)) = p.get("href")
                && safe_url(href)
            {
                a.push_str(&format!(" href=\"{}\"", html_escape(href)));
            }
            if let Some(Value::String(src)) = p.get("src")
                && safe_url(src)
            {
                a.push_str(&format!(" src=\"{}\"", html_escape(src)));
            }
            if let Some(Value::String(alt)) = p.get("alt") {
                a.push_str(&format!(" alt=\"{}\"", html_escape(alt)));
            }
            a
        })
        .unwrap_or_default();
    if tag == "br" || tag == "img" {
        out.push_str(&format!("<{tag}{attrs}>"));
        return;
    }
    if (tag == "h1" || tag == "h2") && title.is_empty() {
        // Capture the first heading text as the extraction title.
        let mut scratch = String::new();
        for child in &items[flight_child_start(items)..] {
            if let Value::String(s) = child {
                scratch.push_str(s);
            }
        }
        let candidate = scratch.trim();
        if !candidate.is_empty() {
            title.push_str(candidate);
        }
    }
    out.push_str(&format!("<{tag}{attrs}>"));
    for child in &items[flight_child_start(items)..] {
        match child {
            Value::String(s) => {
                let clean = s.trim();
                if !clean.is_empty() && !clean.starts_with('$') {
                    out.push_str(&html_escape(clean));
                }
            }
            other => render_flight_value(other, out, title, depth + 1),
        }
    }
    out.push_str(&format!("</{tag}>"));
}

// ---------------------------------------------------------------------------
// __NEXT_DATA__, Nuxt and other embedded state
// ---------------------------------------------------------------------------

const PROSE_KEYS: &[&str] = &[
    "content",
    "articleBody",
    "article_body",
    "body",
    "text",
    "markdown",
    "md",
    "description",
    "summary",
    "excerpt",
    "contentHtml",
    "content_html",
    "rendered",
    "html",
];

const TITLE_KEYS: &[&str] = &["title", "headline", "name"];

/// Parses `<script id="__NEXT_DATA__">` and renders prose-like fields.
pub fn extract_next_data_to_html(raw_html: &str) -> Option<EmbeddedExtraction> {
    let script = find_script(raw_html, "__NEXT_DATA__")?;
    let Ok(data) = serde_json::from_str::<Value>(script.trim()) else {
        return None;
    };
    let mut html = String::new();
    let mut title = String::new();
    collect_prose(&data, &mut html, &mut title, 0);
    if html.trim().is_empty() {
        return None;
    }
    Some(EmbeddedExtraction {
        title,
        html,
        source: "next-data",
    })
}

/// Extracts `__NUXT_DATA__`, `window.__NUXT__`, `__INITIAL_STATE__`,
/// `__PRELOADED_STATE__`, or `__APOLLO_STATE__` payloads.
pub fn extract_nuxt_or_state_to_html(raw_html: &str) -> Option<EmbeddedExtraction> {
    // NUXT's compact JSON array first.
    if let Some(script) = find_script(raw_html, "__NUXT_DATA__")
        && let Ok(Value::Array(data)) = serde_json::from_str::<Value>(script.trim())
    {
        let (title, html) = render_nuxt_data(&data);
        if !html.trim().is_empty() {
            return Some(EmbeddedExtraction {
                title,
                html,
                source: "nuxt-data",
            });
        }
    }
    let globals = [
        ("window.__NUXT__", "nuxt"),
        ("__INITIAL_STATE__", "initial-state"),
        ("window.__INITIAL_STATE__", "initial-state"),
        ("__PRELOADED_STATE__", "preloaded-state"),
        ("window.__PRELOADED_STATE__", "preloaded-state"),
        ("__APOLLO_STATE__", "apollo-state"),
        ("window.__APOLLO_STATE__", "apollo-state"),
    ];
    for (marker, source) in globals {
        let Some(payload) = extract_js_object(raw_html, marker) else {
            continue;
        };
        let Ok(data) = serde_json::from_str::<Value>(&payload) else {
            continue;
        };
        let mut html = String::new();
        let mut title = String::new();
        collect_prose(&data, &mut html, &mut title, 0);
        if !html.trim().is_empty() {
            return Some(EmbeddedExtraction {
                title,
                html,
                source,
            });
        }
    }
    None
}

/// Returns the body of the `<script id="...">` with the given id, if present.
fn find_script(raw_html: &str, id: &str) -> Option<String> {
    let bytes = raw_html.as_bytes();
    // The id must appear verbatim, which rules out most pages in one SIMD scan.
    memmem::find(bytes, id.as_bytes())?;
    let mut gt = Forward::new(bytes.len(), |from, until| {
        memchr(b'>', &bytes[from..until]).map(|i| (from + i, from + i + 1))
    });
    let mut close = Forward::new(bytes.len(), |from, until| {
        closing_tag(raw_html, from, until, &["script"], false)
    });
    let mut pos = 0;
    while let Some(i) = memchr(b'<', &bytes[pos..]) {
        let start = pos + i;
        pos = start + 1;
        if !starts_ci(raw_html, pos, "script") {
            continue;
        }
        let attrs = pos + "script".len();
        let limit = gt.at(attrs).map_or(bytes.len(), |(at, _)| at);
        // The last `id` before the first `>` wins.
        let element = (attrs..limit).rev().find_map(|at| {
            if !starts_ci(raw_html, at, "id") || word_before(raw_html, at) {
                return None;
            }
            let (value, after) = quoted_value(raw_html, at + 2)?;
            let body = gt.at(after)?.1;
            let (body_end, end) = close.at(body)?;
            Some((value, body..body_end, end))
        });
        match element {
            Some((value, body, end)) => {
                if value == id {
                    return Some(raw_html[body].to_string());
                }
                pos = end;
            }
            // Later openers in this tag only see a subset of the same candidates.
            None => pos = limit,
        }
    }
    None
}

/// Extracts the object assigned to `marker` with balanced-brace scanning.
fn extract_js_object(raw_html: &str, marker: &str) -> Option<String> {
    let idx = memmem::find(raw_html.as_bytes(), marker.as_bytes())?;
    let after = &raw_html[idx + marker.len()..];
    let eq = after.find('=')?;
    let rest = &after[eq + 1..];
    let bytes = rest.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }
    if !matches!(bytes[i], b'{' | b'[') {
        return None;
    }
    let mut depth = 0i32;
    let mut in_string = false;
    let mut quote = b'"';
    let mut escaped = false;
    let start = i;
    while i < bytes.len() {
        let b = bytes[i];
        i += 1;
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == quote {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' | b'\'' => {
                in_string = true;
                quote = b;
            }
            b'{' | b'[' => depth += 1,
            b'}' | b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(rest[start..i].to_string());
                }
            }
            _ => {}
        }
    }
    None
}

/// Recursively collects prose fields into HTML paragraphs.
fn collect_prose(v: &Value, html: &mut String, title: &mut String, depth: usize) {
    if depth > 24 || html.len() > MAX_HTML_CHARS {
        return;
    }
    match v {
        Value::Object(map) => {
            for (key, value) in map {
                if TITLE_KEYS.contains(&key.as_str())
                    && title.is_empty()
                    && let Some(s) = value.as_str()
                    && !s.trim().is_empty()
                {
                    title.push_str(s.trim());
                }
                if PROSE_KEYS.contains(&key.as_str())
                    && let Value::String(text) = value
                {
                    let clean = trim_newlines(text.trim());
                    if clean.chars().count() >= PROSE_MIN_CHARS {
                        emit_prose(&clean, html);
                    }
                }
            }
            for (_key, value) in map {
                collect_prose(value, html, title, depth + 1);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_prose(item, html, title, depth + 1);
            }
        }
        _ => {}
    }
}

fn emit_prose(text: &str, html: &mut String) {
    // Only genuine block/inline tags count as markup; prose that merely
    // contains "<T>" or "a < b && c > d" is escaped like any other text.
    if has_real_html_tag(text) {
        html.push_str(&sanitize_html(text));
    } else {
        for para in text.split("\n\n") {
            let clean = para.trim();
            if !clean.is_empty() {
                html.push_str(&format!("<p>{}</p>", html_escape(clean)));
            }
        }
    }
}

const MARKUP_TAGS: &[&str] = &[
    "p",
    "div",
    "span",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "ul",
    "ol",
    "li",
    "dl",
    "dt",
    "dd",
    "table",
    "thead",
    "tbody",
    "tr",
    "td",
    "th",
    "br",
    "hr",
    "a",
    "strong",
    "em",
    "b",
    "i",
    "u",
    "blockquote",
    "pre",
    "code",
    "section",
    "article",
    "header",
    "footer",
    "main",
    "nav",
    "aside",
    "figure",
    "figcaption",
    "img",
    "picture",
    "video",
    "audio",
    "source",
    "sup",
    "sub",
    "mark",
    "small",
    "font",
    "center",
    "script",
    "style",
    "iframe",
];

fn has_real_html_tag(text: &str) -> bool {
    let bytes = text.as_bytes();
    // No whitespace after `<`: "a < b" is prose, "<b>" is a tag.
    memchr_iter(b'<', bytes).any(|i| {
        let start = i + 1 + usize::from(bytes.get(i + 1) == Some(&b'/'));
        let len = bytes[start..]
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric())
            .count();
        MARKUP_TAGS
            .iter()
            .any(|tag| tag.len() == len && starts_ci(text, start, tag))
            && !word_after(text, start + len)
    })
}

const BLOCKED_TAGS: [&str; 12] = [
    "script", "style", "iframe", "object", "embed", "meta", "base", "link", "form", "template",
    "svg", "math",
];

struct BlockedTag {
    start: usize,
    end: usize,
    name: &'static str,
    closing: bool,
}

/// Finds the next opening or closing tag on the blocklist.
///
/// `gt` carries the last `>` found between calls with a rising `pos`.
fn next_blocked_tag(html: &str, mut pos: usize, gt: &mut usize) -> Option<BlockedTag> {
    let bytes = html.as_bytes();
    while let Some(i) = memchr(b'<', &bytes[pos..]) {
        let start = pos + i;
        pos = start + 1;
        let mut at = skip_ws(html, pos);
        let closing = bytes.get(at) == Some(&b'/');
        if closing {
            at = skip_ws(html, at + 1);
        }
        let Some(name) = BLOCKED_TAGS
            .into_iter()
            .find(|name| starts_ci(html, at, name) && !word_after(html, at + name.len()))
        else {
            continue;
        };
        let after = at + name.len();
        if *gt < after {
            *gt = memchr(b'>', &bytes[after..]).map_or(bytes.len(), |i| after + i);
        }
        return Some(BlockedTag {
            start,
            end: (*gt + 1).min(bytes.len()),
            name,
            closing,
        });
    }
    None
}

/// Cuts each blocked tag from its start to the offset `end_of` returns.
fn cut_tags(html: &str, end_of: impl Fn(&BlockedTag) -> Option<usize>) -> Option<String> {
    let mut kept = Kept::new(html);
    let (mut pos, mut gt) = (0, 0);
    while let Some(tag) = next_blocked_tag(html, pos, &mut gt) {
        match end_of(&tag) {
            Some(end) => {
                kept.cut(tag.start, end);
                pos = end;
            }
            None => pos = tag.start + 1,
        }
    }
    kept.finish()
}

/// Removes blocked elements (to EOF when unclosed) and stray tags.
fn strip_blocked_tags(html: &str) -> Option<String> {
    // Clean markup costs this one scan.
    next_blocked_tag(html, 0, &mut 0)?;
    let mut current = Cow::Borrowed(html);
    // Whole elements go first, one kind at a time, so a stray tag cannot hide an opener.
    for name in BLOCKED_TAGS {
        if matches!(name, "embed" | "meta" | "base" | "link") {
            continue;
        }
        let next = cut_tags(&current, |tag| {
            (!tag.closing && tag.name == name).then(|| {
                closing_tag(&current, tag.end, current.len(), &[name], true)
                    .map_or(current.len(), |(_, end)| end)
            })
        });
        if let Some(next) = next {
            current = Cow::Owned(next);
        }
    }
    if let Some(next) = cut_tags(&current, |tag| Some(tag.end)) {
        current = Cow::Owned(next);
    }
    match current {
        Cow::Owned(out) => Some(out),
        Cow::Borrowed(_) => None,
    }
}

/// Returns the end of the `=value` following an event handler name.
fn handler_value_end(s: &str, name_end: usize) -> Option<usize> {
    let at = skip_ws(s, eat(s, name_end, b'=')?);
    if let Some(&quote @ (b'"' | b'\'')) = s.as_bytes().get(at)
        && let Some(i) = memchr(quote, &s.as_bytes()[at + 1..])
    {
        return Some(at + i + 2);
    }
    let len = s[at..]
        .find(|c: char| c == '>' || c.is_whitespace())
        .unwrap_or(s.len() - at);
    (len > 0).then_some(at + len)
}

fn safe_url(value: &str) -> bool {
    let mut scheme = String::new();
    let mut rest = value;
    while let Some(mut ch) = rest.chars().next() {
        rest = &rest[ch.len_utf8()..];
        if ch == '&' {
            if let Some(number) = rest.strip_prefix('#') {
                let (digits, radix) = number
                    .strip_prefix(['x', 'X'])
                    .map_or((number, 10), |s| (s, 16));
                let len = digits
                    .bytes()
                    .take_while(|b| {
                        if radix == 16 {
                            b.is_ascii_hexdigit()
                        } else {
                            b.is_ascii_digit()
                        }
                    })
                    .count();
                if len != 0 {
                    ch = u32::from_str_radix(&digits[..len], radix)
                        .ok()
                        .and_then(char::from_u32)
                        .unwrap_or(char::REPLACEMENT_CHARACTER);
                    rest = digits[len..].strip_prefix(';').unwrap_or(&digits[len..]);
                }
            } else {
                for (entity, decoded) in [
                    ("colon;", ':'),
                    ("Tab;", '\t'),
                    ("NewLine;", '\n'),
                    ("sol;", '/'),
                    ("quest;", '?'),
                    ("num;", '#'),
                ] {
                    if let Some(tail) = rest.strip_prefix(entity) {
                        ch = decoded;
                        rest = tail;
                        break;
                    }
                }
            }
        }
        match ch {
            '/' | '?' | '#' => return true,
            ':' => return matches!(scheme.as_str(), "http" | "https" | "mailto" | "tel"),
            '\0'..=' ' => (),
            _ if scheme.len() < 7 => scheme.push(ch.to_ascii_lowercase()),
            _ => (),
        }
    }
    true
}

fn unsafe_attribute_end(html: &str, at: usize, budget: &mut usize) -> Option<usize> {
    let name = [
        "href",
        "src",
        "action",
        "formaction",
        "xlink:href",
        "data",
        "poster",
    ]
    .into_iter()
    .find(|n| starts_ci(html, at, n))?;
    let start = skip_ws(html, eat(html, at + name.len(), b'=')?);
    let rest = &html[start..];
    let (value, end) = if let Some(quote @ ('\'' | '"')) = rest.chars().next() {
        let len = rest[1..].find(quote).unwrap_or(rest.len() - 1);
        (&rest[1..1 + len], (start + len + 2).min(html.len()))
    } else {
        let len = rest
            .find(|c: char| c.is_ascii_whitespace() || c == '>')
            .unwrap_or(rest.len());
        (&rest[..len], start + len)
    };
    // Malformed attributes can overlap and repeatedly scan the same suffix.
    if value.len() > *budget {
        return Some(html.len());
    }
    *budget -= value.len();
    (!safe_url(value)).then_some(end)
}

fn strip_active_text(html: &str) -> Option<String> {
    let bytes = html.as_bytes();
    let mut kept = Kept::new(html);
    let mut at = 0;
    // Names ending before this offset are already known to carry no value.
    let mut no_handler_before = 0;
    let mut url_budget = html.len().saturating_mul(4);
    while at < bytes.len() {
        let end = match bytes[at] {
            b if matches!(
                b.to_ascii_lowercase(),
                b'h' | b's' | b'a' | b'f' | b'x' | b'd' | b'p'
            ) && !word_before(html, at) =>
            {
                unsafe_attribute_end(html, at, &mut url_budget)
            }
            b'o' | b'O'
                if at >= no_handler_before
                    && starts_ci(html, at, "on")
                    && !word_before(html, at) =>
            {
                let name_end = at
                    + 2
                    + bytes[at + 2..]
                        .iter()
                        .take_while(|&&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                        .count();
                let end = handler_value_end(html, name_end);
                if end.is_none() {
                    no_handler_before = name_end;
                }
                end
            }
            b'j' | b'J' if starts_ci(html, at, "javascript") => {
                eat(html, at + "javascript".len(), b':')
            }
            _ => None,
        };
        match end {
            Some(end) => {
                kept.cut(at, end);
                at = end;
            }
            None => at += 1,
        }
    }
    kept.finish()
}

/// Strips blocked elements and active-content attributes.
///
/// Markup that keeps re-forming active content is dropped.
fn sanitize_html(html: &str) -> Cow<'_, str> {
    let mut current = Cow::Borrowed(html);
    // A removal can splice its neighbours into new active content, so rescan.
    for _ in 0..4 {
        let tags = strip_blocked_tags(&current);
        let text = strip_active_text(tags.as_deref().unwrap_or(&current));
        match text.or(tags) {
            Some(next) => current = Cow::Owned(next),
            None => return current,
        }
    }
    Cow::Borrowed("")
}

/// Renders the compact Nuxt payload array (deduplicated value references).
fn render_nuxt_data(data: &[Value]) -> (String, String) {
    let mut title = String::new();
    let mut html = String::new();

    // Key/value pairs sit interleaved in the flat array.
    let mut i = 0usize;
    let mut emitted = HashSet::new();
    let mut titles = HashSet::new();
    while i + 1 < data.len() {
        if html.len() >= MAX_HTML_CHARS {
            break;
        }
        if let Some(key) = data[i].as_str() {
            if TITLE_KEYS.contains(&key) && title.is_empty() {
                if let Some((idx, s)) = nuxt_resolve(data, i + 1, 0)
                    && titles.insert(idx)
                {
                    title.push_str(s.trim());
                }
            } else if PROSE_KEYS.contains(&key)
                && let Some((idx, s)) = nuxt_resolve(data, i + 1, 0)
                && emitted.insert(idx)
            {
                let clean = trim_newlines(s.trim());
                if clean.chars().count() >= PROSE_MIN_CHARS {
                    emit_prose(&clean, &mut html);
                }
            }
        }
        i += 1;
    }
    if html.is_empty() {
        // Fallback: long standalone strings in the payload.
        for value in data {
            if let Some(s) = value.as_str() {
                let clean = trim_newlines(s.trim());
                if clean.chars().count() >= 256 && !clean.starts_with('/') && !clean.contains(';') {
                    emit_prose(&clean, &mut html);
                    if html.len() >= MAX_HTML_CHARS {
                        break;
                    }
                }
            }
        }
    }
    html.truncate(crate::slice::utf8_prefix(&html, MAX_HTML_CHARS).len());
    (title, html)
}

fn nuxt_resolve(data: &[Value], index: usize, depth: usize) -> Option<(usize, &str)> {
    if depth > 8 {
        return None;
    }
    match data.get(index)? {
        Value::Number(n) => {
            let idx = n.as_u64()? as usize;
            nuxt_resolve(data, idx, depth + 1)
        }
        Value::String(s) => Some((index, s)),
        Value::Array(items) => {
            if let Some(marker) = items.first().and_then(|v| v.as_str())
                && matches!(marker, "Reactive" | "ShallowReactive" | "Proxy")
                && let Some(Value::Number(n)) = items.get(1)
            {
                let idx = n.as_u64()? as usize;
                return nuxt_resolve(data, idx, depth + 1);
            }
            None
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Framesets
// ---------------------------------------------------------------------------

/// Finds the first `src="..."` before the tag's first `>`.
///
/// On failure returns the offset where the scan stopped.
fn frame_src(s: &str, from: usize) -> Result<(&str, usize), usize> {
    let bytes = s.as_bytes();
    let mut at = from;
    while at < bytes.len() && bytes[at] != b'>' {
        if starts_ci(s, at, "src")
            && !word_before(s, at)
            && let Some(found) = quoted_value(s, at + 3)
        {
            return Ok(found);
        }
        at += 1;
    }
    Err(at)
}

/// Detects `<frameset>`/`<frame src>` documents and resolves frame URLs.
pub fn detect_frameset_urls(raw_html: &str, base_url: &str) -> Vec<String> {
    let bytes = raw_html.as_bytes();
    if !memchr_iter(b'<', bytes).any(|i| starts_ci(raw_html, i + 1, "frameset")) {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some(i) = memchr(b'<', &bytes[pos..]) {
        pos += i + 1;
        let Some(name) = ["frame", "iframe"]
            .into_iter()
            .find(|name| starts_ci(raw_html, pos, name) && !word_after(raw_html, pos + name.len()))
        else {
            continue;
        };
        match frame_src(raw_html, pos + name.len()) {
            Ok((src, end)) => {
                pos = end;
                if !src.is_empty()
                    && let Some(url) = resolve_url(base_url, src)
                    && !out.contains(&url)
                {
                    out.push(url);
                }
            }
            Err(stop) => pos = stop,
        }
    }
    out
}

fn resolve_url(base: &str, target: &str) -> Option<String> {
    Url::parse(base)
        .ok()
        .and_then(|base| base.join(target).ok())
        .map(|u| u.to_string())
}

// ---------------------------------------------------------------------------
// Framework data URL discovery
// ---------------------------------------------------------------------------

/// Builds candidate JSON/feed probe URLs for known site generators.
pub fn discover_framework_data_urls(raw_html: &str, page_url: &str) -> Vec<(&'static str, String)> {
    let mut out: Vec<(&'static str, String)> = Vec::new();
    let base = Url::parse(page_url).ok();

    if let Some(url) = append_path(page_url, "__data.json") {
        out.push(("sveltekit", url));
    }
    if let Some(url) = append_path(page_url, "_payload.json") {
        out.push(("nuxt", url));
    }
    if let Some(base) = &base {
        // Gatsby expects /page-data/<route>/page-data.json (index for "/").
        let route = base.path().trim_end_matches('/');
        let gatsby_path = if route.is_empty() {
            "/page-data/index/page-data.json".to_string()
        } else {
            format!("/page-data{route}/page-data.json")
        };
        if let Ok(url) = base.join(&gatsby_path) {
            out.push(("gatsby", url.to_string()));
        }
    }
    if let Some(base) = &base
        && let Some(slug) = base.path().rsplit('/').find(|s| !s.is_empty())
    {
        if let Ok(url) = base.join(&format!("/wp-json/wp/v2/posts?slug={slug}&per_page=1")) {
            out.push(("wordpress", url.to_string()));
        }
        if let Ok(url) = base.join(&format!("/wp-json/wp/v2/pages?slug={slug}&per_page=1")) {
            out.push(("wordpress", url.to_string()));
        }
    }
    // Alternate feed links advertised in the page head.
    let bytes = raw_html.as_bytes();
    let mut pos = 0;
    while let Some(i) = memchr(b'<', &bytes[pos..]) {
        pos += i + 1;
        if !starts_ci(raw_html, pos, "link") || word_after(raw_html, pos + 4) {
            continue;
        }
        let attrs = pos + 4;
        let Some((kind, href, end)) =
            feed_link(raw_html, attrs, true).or_else(|| feed_link(raw_html, attrs, false))
        else {
            // Later openers in this tag only see a subset of the same attributes.
            pos = memchr(b'>', &bytes[attrs..]).map_or(bytes.len(), |i| attrs + i);
            continue;
        };
        pos = end;
        if href.is_empty() {
            continue;
        }
        let label = if kind.contains("atom") { "atom" } else { "rss" };
        if let Some(url) = resolve_url(page_url, href)
            && !out.iter().any(|(_, u)| *u == url)
        {
            out.push((label, url));
        }
    }
    out
}

/// Returns the first occurrence of `name` before `>` that `parse` accepts.
fn first_attr<T>(
    s: &str,
    from: usize,
    name: &str,
    parse: impl Fn(usize) -> Option<T>,
) -> Option<T> {
    let bytes = s.as_bytes();
    (from..bytes.len())
        .take_while(|&at| bytes[at] != b'>')
        .filter(|&at| starts_ci(s, at, name))
        .find_map(|at| parse(at + name.len()))
}

/// Matches `= "expected"`, allowing mismatched quotes.
fn loose_quoted<'a>(s: &'a str, at: usize, expected: &str) -> Option<(&'a str, usize)> {
    let bytes = s.as_bytes();
    let quote = |at: usize| matches!(bytes.get(at), Some(b'"' | b'\''));
    let at = skip_ws(s, eat(s, at, b'=')?);
    let start = at + 1;
    let end = start + expected.len();
    (quote(at) && starts_ci(s, start, expected) && quote(end)).then(|| (&s[start..end], end + 1))
}

/// Parses `rel=alternate` and a feed `type` (in either order), then `href`.
fn feed_link(s: &str, attrs: usize, rel_first: bool) -> Option<(&str, &str, usize)> {
    let rel = |from| first_attr(s, from, "rel", |at| loose_quoted(s, at, "alternate"));
    let feed_type = |from| {
        first_attr(s, from, "type", |at| {
            loose_quoted(s, at, "application/rss+xml")
                .or_else(|| loose_quoted(s, at, "application/atom+xml"))
        })
    };
    let (kind, after) = if rel_first {
        feed_type(rel(attrs)?.1)?
    } else {
        let (kind, after) = feed_type(attrs)?;
        (kind, rel(after)?.1)
    };
    let (href, end) = first_attr(s, after, "href", |at| quoted_value(s, at))?;
    Some((kind, href, end))
}

fn append_path(page_url: &str, file: &str) -> Option<String> {
    let base = Url::parse(page_url).ok()?;
    let joined = if base.path().ends_with('/') {
        format!("{}{}", base.path(), file)
    } else {
        format!("{}/{}", base.path(), file)
    };
    base.join(&joined).ok().map(|u| u.to_string())
}

// ---------------------------------------------------------------------------
// RSS / Atom feeds
// ---------------------------------------------------------------------------

/// Renders RSS 2.0 or Atom 1.0 entries into semantic HTML.
pub fn extract_feed_to_html(xml: &str) -> Option<EmbeddedExtraction> {
    let mut reader = Reader::from_reader(xml.as_bytes());
    let mut is_atom = false;
    let mut stack: Vec<String> = Vec::new();
    let mut channel_title = String::new();
    let mut item_title = String::new();
    let mut item_link = String::new();
    let mut item_description = String::new();
    let mut current_text = String::new();
    let mut items_html = String::new();
    let mut in_item = false;
    let mut in_feed_title = false;
    let mut item_count = 0;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = local_name(&e);
                if !in_item && (name == "feed") {
                    is_atom = true;
                }
                if !in_item && (name == "channel" || name == "feed") {
                    in_feed_title = true;
                }
                if matches!(name.as_str(), "item" | "entry") {
                    in_item = true;
                    item_title.clear();
                    item_link.clear();
                    item_description.clear();
                    current_text.clear();
                    if name == "entry" {
                        is_atom = true;
                    }
                }
                if in_item && name == "link" && is_atom {
                    item_link = attr_by_local(&e, "href").unwrap_or_default();
                }
                current_text.clear();
                stack.push(name);
            }
            Ok(Event::Empty(e)) => {
                let name = local_name(&e);
                if in_item && name == "link" {
                    item_link = attr_by_local(&e, "href").unwrap_or_default();
                }
            }
            Ok(event @ (Event::Text(_) | Event::CData(_) | Event::GeneralRef(_))) => {
                push_xml_text(&mut current_text, &event);
            }
            Ok(Event::End(e)) => {
                let name = end_name(&e);
                let text = current_text.trim().to_string();
                match name.as_str() {
                    "title" => {
                        if in_item {
                            item_title = text;
                        } else if in_feed_title && channel_title.is_empty() {
                            channel_title = text;
                        }
                    }
                    "link" => {
                        if in_item && !is_atom {
                            item_link = text;
                        }
                    }
                    "description" | "summary" | "content" => {
                        if in_item {
                            item_description = text;
                        }
                    }
                    "item" | "entry" => {
                        if !item_title.is_empty() || !item_description.is_empty() {
                            let heading = if item_link.is_empty() || !safe_url(&item_link) {
                                format!("<h2>{}</h2>", html_escape(&item_title))
                            } else {
                                format!(
                                    "<h2><a href=\"{}\">{}</a></h2>",
                                    html_escape(&item_link),
                                    html_escape(&item_title)
                                )
                            };
                            items_html.push_str("<article class=\"feed-item\">");
                            items_html.push_str(&heading);
                            if !item_description.is_empty() {
                                items_html
                                    .push_str(&format!("<p>{}</p>", xml_escape(&item_description)));
                            }
                            items_html.push_str("</article>");
                            item_count += 1;
                        }
                        in_item = false;
                    }
                    "channel" | "feed" => {
                        in_feed_title = false;
                    }
                    _ => {}
                }
                current_text.clear();
                stack.pop();
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    let _ = is_atom;
    if item_count == 0 && channel_title.is_empty() {
        return None;
    }
    let mut html = String::new();
    if !channel_title.is_empty() {
        html.push_str(&format!("<h1>{}</h1>", html_escape(&channel_title)));
    }
    html.push_str(&items_html);
    Some(EmbeddedExtraction {
        title: channel_title,
        html,
        source: if xml.contains("<feed") { "atom" } else { "rss" },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_article_json_ld() {
        let body = "First paragraph of the article.\n\nSecond paragraph continues here.";
        let json = format!(
            r#"{{"@type":"NewsArticle","headline":"Big Story","description":"A short summary","articleBody":{body:?},"datePublished":"2026-01-02"}}"#
        );
        let out = extract_json_ld_to_html(std::slice::from_ref(&json), false).unwrap();
        assert_eq!(out.source, "json-ld");
        assert_eq!(out.title, "Big Story");
        assert!(out.html.contains("<h1>Big Story</h1>"), "{}", out.html);
        assert!(
            out.html.contains("<p>First paragraph of the article.</p>"),
            "{}",
            out.html
        );
        assert!(
            out.html.contains("<p>Second paragraph continues here.</p>"),
            "{}",
            out.html
        );
        assert!(out.html.contains("<time>2026-01-02</time>"), "{}", out.html);

        let sparse = extract_json_ld_to_html(std::slice::from_ref(&json), true).unwrap();
        assert!(sparse.html.contains("<h1>Big Story</h1>"));
        assert!(!sparse.html.contains("First paragraph"), "{}", sparse.html);
    }

    #[test]
    fn renders_faq_json_ld() {
        let json = r#"{"@type":"FAQPage","mainEntity":[
        {"name":"How does it work?","acceptedAnswer":{"text":"Like this."}},
        {"name":"Is it free?","acceptedAnswer":{"text":"Yes."}}]}"#;
        let out = extract_json_ld_to_html(&[json.into()], false).unwrap();
        assert!(
            out.html.contains("<h3>How does it work?</h3>"),
            "{}",
            out.html
        );
        assert!(out.html.contains("<p>Like this.</p>"), "{}", out.html);
        assert!(out.html.contains("<h3>Is it free?</h3>"), "{}", out.html);
    }

    #[test]
    fn renders_product_and_recipe_json_ld() {
        let product = r#"{"@type":"Product","name":"Widget","description":"A useful widget","offers":{"price":"19.99","priceCurrency":"USD","url":"https://x/w"}}"#;
        let out = extract_json_ld_to_html(&[product.into()], false).unwrap();
        assert_eq!(out.title, "Widget");
        assert!(out.html.contains("<h2>Widget</h2>"), "{}", out.html);
        assert!(
            out.html.contains("<a href=\"https://x/w\">19.99</a>"),
            "{}",
            out.html
        );

        let recipe = r#"{"@type":"Recipe","name":"Pancakes","description":"Fluffy pancakes",
        "recipeIngredient":["2 cups flour","1 egg"],
        "recipeInstructions":[{"@type":"HowToStep","text":"Mix dry"},{"@type":"HowToStep","text":"Fry"}]}"#;
        let out = extract_json_ld_to_html(&[recipe.into()], false).unwrap();
        assert!(out.html.contains("<li>2 cups flour</li>"), "{}", out.html);
        assert!(out.html.contains("<li>Mix dry</li>"), "{}", out.html);
        let sparse = extract_json_ld_to_html(&[recipe.into()], true).unwrap();
        assert!(!sparse.html.contains("Mix dry"), "{}", sparse.html);
    }

    #[test]
    fn renders_howto_event_and_itemlist_json_ld() {
        let howto = r#"{"@type":"HowTo","name":"Setup","step":[{"@type":"HowToStep","text":"Install"},{"@type":"HowToStep","text":"Run"}]}"#;
        let out = extract_json_ld_to_html(&[howto.into()], false).unwrap();
        assert!(out.html.contains("<li>Install</li>"), "{}", out.html);

        let event = r#"{"@type":"Event","name":"Meetup","startDate":"2026-03-01","location":{"name":"Hall B"},"description":"Talks"}"#;
        let out = extract_json_ld_to_html(&[event.into()], false).unwrap();
        assert!(out.html.contains("<time>2026-03-01</time>"), "{}", out.html);
        assert!(
            out.html.contains("<p class=\"location\">Hall B</p>"),
            "{}",
            out.html
        );

        let list = r#"{"@type":"ItemList","itemListElement":[{"item":{"name":"One","url":"https://x/1"}},{"name":"Two"}]}"#;
        let out = extract_json_ld_to_html(&[list.into()], false).unwrap();
        assert!(
            out.html.contains("<a href=\"https://x/1\">One</a>"),
            "{}",
            out.html
        );
        assert!(out.html.contains("<li>Two</li>"), "{}", out.html);
    }

    #[test]
    fn json_ld_requires_recognized_type() {
        assert!(extract_json_ld_to_html(&["{\"@type\":\"Person\"}".into()], false).is_none());
        assert!(extract_json_ld_to_html(&["not json".into()], false).is_none());
    }

    #[test]
    fn decodes_rsc_flight_chunks() {
        let html = r#"<html><body>
<script>self.__next_f.push([1,"a:[\"$\",\"h1\",{\"title\":\"x\"},\"Flight Post\"]\n"])</script>
<script>self.__next_f.push([1,"b:[\"$\",\"p\",null,\"Flight body text with a bit of length\"]\n"])</script>
<script>self.__next_f.push([1,"c:[\"$\",\"a\",{\"href\":\"https://x/y\"},\"a link\"]\n"])</script>
</body></html>"#;
        let out = extract_rsc_flight_to_html(html).unwrap();
        assert_eq!(out.source, "rsc-flight");
        assert!(out.html.contains("<h1>Flight Post</h1>"), "{}", out.html);
        assert!(
            out.html
                .contains("<p>Flight body text with a bit of length</p>"),
            "{}",
            out.html
        );
        assert!(
            out.html.contains("<a href=\"https://x/y\">a link</a>"),
            "{}",
            out.html
        );
        assert!(extract_rsc_flight_to_html("<html>no chunks</html>").is_none());
    }

    #[test]
    fn decodes_next_data_script() {
        let long_text = "This article body is definitely long enough to pass the prose threshold, which requires at least one hundred twenty characters of prose in the embedded JSON state.";
        let next = format!(
            r#"<script id="__NEXT_DATA__" type="application/json">{{"props":{{"pageProps":{{"post":{{"title":"Next Post","content":{long_text:?}}}}}}}}}</script>"#
        );
        let out = extract_next_data_to_html(&next).unwrap();
        assert_eq!(out.source, "next-data");
        assert!(out.html.contains("<p>This article body"), "{}", out.html);
        assert!(extract_next_data_to_html("<script id=\"__NEXT_DATA__\">{}</script>").is_none());
    }

    #[test]
    fn decodes_nuxt_data_array() {
        let long_text = "Nuxt content body that is long enough to pass the prose threshold check of one hundred twenty characters, so this sentence keeps going with extra words.";
        let script = format!(
            r#"<script id="__NUXT_DATA__" type="application/json">["title",4,"content",5,"Nuxt Post",{long_text:?}]</script>"#
        );
        let out = extract_nuxt_or_state_to_html(&script).unwrap();
        assert_eq!(out.source, "nuxt-data");
        assert_eq!(out.title, "Nuxt Post");
        assert!(out.html.contains("<p>Nuxt content body"), "{}", out.html);
    }

    #[test]
    fn decodes_initial_and_apollo_state() {
        let long_text = "State body text that is long enough to pass the prose threshold check of one hundred twenty characters, so this sentence keeps going with more words.";
        let state = format!(
            r#"<script>window.__INITIAL_STATE__ = {{"post":{{"title":"State Post","content":{long_text:?}}}}};</script>"#
        );
        let out = extract_nuxt_or_state_to_html(&state).unwrap();
        assert_eq!(out.source, "initial-state");
        assert!(out.html.contains("<p>State body text"), "{}", out.html);

        let apollo = format!(
            r#"<script>window.__APOLLO_STATE__ = {{"Article:1":{{"title":"Apollo Post","content":{long_text:?}}}}};</script>"#
        );
        let out = extract_nuxt_or_state_to_html(&apollo).unwrap();
        assert_eq!(out.source, "apollo-state");
        assert!(out.html.contains("<p>State body text"), "{}", out.html);
    }

    #[test]
    fn detects_frame_urls() {
        let html = "<frameset cols=\"20%,80%\"><frame src=\"menu.html\" /><frame src='/main.html'></frameset>";
        let urls = detect_frameset_urls(html, "https://x.com/docs/index.html");
        assert_eq!(urls.len(), 2);
        assert!(urls.contains(&"https://x.com/docs/menu.html".to_string()));
        assert!(urls.contains(&"https://x.com/main.html".to_string()));
        assert!(detect_frameset_urls("<html><body>plain</body></html>", "https://x/").is_empty());
    }

    #[test]
    fn discovers_framework_urls() {
        let html =
            r#"<link rel="alternate" type="application/rss+xml" title="RSS" href="/feed.xml"/>"#;
        let urls = discover_framework_data_urls(html, "https://x.com/blog/post");
        let lookup = |label: &str| {
            urls.iter()
                .find(|(l, _)| *l == label)
                .map(|(_, u)| u.clone())
                .unwrap_or_default()
        };
        assert_eq!(lookup("sveltekit"), "https://x.com/blog/post/__data.json");
        assert_eq!(lookup("nuxt"), "https://x.com/blog/post/_payload.json");
        assert_eq!(
            lookup("gatsby"),
            "https://x.com/page-data/blog/post/page-data.json"
        );
        assert_eq!(
            lookup("wordpress"),
            "https://x.com/wp-json/wp/v2/posts?slug=post&per_page=1"
        );
        assert_eq!(lookup("rss"), "https://x.com/feed.xml");

        let home = discover_framework_data_urls("", "https://x.com/");
        assert!(home.iter().any(|(l, u)| *l == "gatsby" && u == "https://x.com/page-data/index/page-data.json"));
        assert!(
            home.iter()
                .any(|(l, u)| *l == "sveltekit" && u == "https://x.com/__data.json")
        );
    }

    #[test]
    fn parses_rss_feed() {
        let rss = r#"<?xml version="1.0"?>
<rss version="2.0"><channel>
<title>Tech News</title>
<item><title>First Post</title><link>https://x.com/1</link><description>Hello &amp; welcome</description></item>
<item><title>Second Post</title><link>https://x.com/2</link><description>More words</description></item>
</channel></rss>"#;
        let out = extract_feed_to_html(rss).unwrap();
        assert_eq!(out.source, "rss");
        assert_eq!(out.title, "Tech News");
        assert!(out.html.contains("<h1>Tech News</h1>"), "{}", out.html);
        assert!(
            out.html
                .contains("<a href=\"https://x.com/1\">First Post</a>"),
            "{}",
            out.html
        );
        assert!(out.html.contains("Hello &amp; welcome"), "{}", out.html);
        assert!(out.html.contains("Second Post"), "{}", out.html);
    }

    #[test]
    fn parses_atom_feed() {
        let atom = r#"<?xml version="1.0"?>
<feed xmlns="http://www.w3.org/2005/Atom">
<title>Atom Feed</title>
<entry><title>Entry A</title><link href="https://x.com/a"/><summary>Sum A</summary></entry>
</feed>"#;
        let out = extract_feed_to_html(atom).unwrap();
        assert_eq!(out.source, "atom");
        assert_eq!(out.title, "Atom Feed");
        assert!(
            out.html.contains("<a href=\"https://x.com/a\">Entry A</a>"),
            "{}",
            out.html
        );
        assert!(out.html.contains("<p>Sum A</p>"), "{}", out.html);
        assert!(extract_feed_to_html("<html>not a feed</html>").is_none());
    }

    fn unescape_js(literal: &str) -> String {
        let mut out = String::new();
        unescape_js_into(literal, &mut out);
        out
    }

    #[test]
    fn unescapes_js_literals() {
        assert_eq!(unescape_js(r#""line\nbreak""#), "line\nbreak");
        assert_eq!(unescape_js(r#""quote: \" done""#), "quote: \" done");
        assert_eq!(unescape_js(r#""emoji: \uD83D\uDE00""#), "emoji: \u{1F600}");
    }

    #[test]
    fn prose_with_bare_angle_brackets_is_escaped() {
        let long_text = "Comparison prose such as a < b && c > d keeps flowing well past the one hundred twenty character prose threshold, and it also mentions <T> tags and an unterminated </word in passing.";
        let next = format!(
            r#"<script id="__NEXT_DATA__" type="application/json">{{"post":{{"title":"Angles","content":{long_text:?}}}}}</script>"#
        );
        let out = extract_next_data_to_html(&next).unwrap();
        assert!(
            out.html.contains("&lt; b &amp;&amp; c &gt;"),
            "{}",
            out.html
        );
        assert!(out.html.contains("&lt;T&gt;"), "{}", out.html);
        assert!(!out.html.contains("<T>"), "{}", out.html);
    }

    #[test]
    fn prose_with_real_html_is_sanitized() {
        // JSON embedded in HTML must escape the inner `</script>` as `<\/script>`.
        let content_json = r#"Intro paragraph that is long enough to pass the one hundred twenty character prose threshold for embedded state. <p onclick=\"evil()\">Keep this paragraph.</p><script>alert(1)<\/script><style>body{}</style><iframe src=\"javascript:evil()\"></iframe><a href=\"javascript:pwn()\">link</a>"#;
        let next = format!(
            r#"<script id="__NEXT_DATA__" type="application/json">{{"post":{{"title":"Sanitized","content":"{content_json}"}}}}</script>"#
        );
        let out = extract_next_data_to_html(&next).unwrap();
        assert!(out.html.contains("Keep this paragraph."), "{}", out.html);
        assert!(!out.html.contains("<script"), "{}", out.html);
        assert!(!out.html.contains("alert(1)"), "{}", out.html);
        assert!(!out.html.contains("<style"), "{}", out.html);
        assert!(!out.html.contains("<iframe"), "{}", out.html);
        assert!(!out.html.contains("onclick"), "{}", out.html);
        assert!(!out.html.contains("javascript:"), "{}", out.html);
    }

    #[test]
    fn sanitizer_covers_unclosed_stray_and_spliced_markup() {
        for (input, expected) in [
            ("<p>a</p><script>alert(1)", "<p>a</p>"),
            ("<p>a</p>< / IFrame >b", "<p>a</p>b"),
            ("<p>a</p><scr<style></style>ipt>x", "<p>a</p>x"),
            (r#"<p>a</p><on=""script>alert(1)"#, "<p>a</p>"),
            ("javajavascript:script:x", "x"),
            ("<a on-click = go() data-x>", "<a  data-x>"),
            ("<p>keep <script", "<p>keep "),
        ] {
            assert_eq!(sanitize_html(input), expected, "{input}");
        }
        let nested = format!("{}{}", "java".repeat(32), "script:".repeat(32));
        assert_eq!(sanitize_html(&nested), "");
        assert!(matches!(sanitize_html("<p>clean</p>"), Cow::Borrowed(_)));
    }

    #[test]
    fn hostile_markup_is_scanned_in_linear_time() {
        let started = std::time::Instant::now();
        for unit in [
            "<script ",
            "<iframe ",
            "</style ",
            "<script id=x ",
            "<script id=\"x\">",
            "on-",
            "href=",
            "<link ",
            "<frame ",
        ] {
            let body = format!("<frameset>__NEXT_DATA__{}>", unit.repeat(40_000));
            sanitize_html(&body);
            sanitize_html(&body[..body.len() - 1]);
            find_script(&body, "__NEXT_DATA__");
            find_script(&body[..body.len() - 1], "__NEXT_DATA__");
            detect_frameset_urls(&body, "https://x.com/");
            discover_framework_data_urls(&body, "https://x.com/");
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
    }

    #[test]
    fn deeply_nested_json_does_not_overflow() {
        // Beyond serde_json's own recursion limit the payload is rejected.
        let deep = format!("{}{}", "[".repeat(300), "]".repeat(300));
        let next = format!(
            r#"<script id="__NEXT_DATA__" type="application/json">{{"post":{{"content":{deep}}}}}</script>"#
        );
        assert!(extract_next_data_to_html(&next).is_none());

        // Within the parse limit, walkers are depth-bounded instead of recursing freely.
        let mut value = Value::String("deep prose text that is long enough to pass the one hundred twenty character threshold for sure yes".into());
        for _ in 0..60 {
            value = Value::Array(vec![value]);
        }
        let texts = instruction_texts(&value);
        assert_eq!(texts.len(), 1, "depth cap keeps the leaf reachable");
        // Beyond the walker cap the recursion stops instead of overflowing.
        let mut hostile = Value::String("x".into());
        for _ in 0..500 {
            hostile = Value::Array(vec![hostile]);
        }
        assert!(instruction_texts(&hostile).is_empty());
    }

    #[test]
    fn strips_obfuscated_attributes_and_blocked_tags() {
        for url in [
            "jav&#x61;script:x",
            "javascript&#58;x",
            "java\tscript:x",
            "java\nscript:x",
            "vbscript:x",
            "data:text/html,x",
            "data&colon;x",
            "java&Tab;script:x",
            "file:x",
        ] {
            assert_eq!(
                sanitize_html(&format!("<a href=\"{url}\">ok</a>")),
                "<a >ok</a>"
            );
        }
        for attr in [
            "href",
            "src",
            "action",
            "formaction",
            "xlink:href",
            "data",
            "poster",
        ] {
            assert_eq!(
                sanitize_html(&format!("<a {attr}=data:evil>ok</a>")),
                "<a >ok</a>"
            );
        }
        for name in BLOCKED_TAGS {
            assert_eq!(sanitize_html(&format!("ok<{name}")), "ok");
        }
        assert_eq!(
            sanitize_html("<meta><base><embed><link>ok<svg>bad</svg>"),
            "ok"
        );
        for url in ["/x:y", "?a:b", "#x:y", "HTTPS://x", "tel:1", "mailto:a"] {
            assert!(safe_url(url));
        }
    }
    #[test]
    fn nuxt_emits_shared_text_once() {
        let mut data = vec![Value::String("word ".repeat(2000))];
        for _ in 0..100_000 {
            data.extend([Value::from("content"), Value::from(0)]);
        }
        assert_eq!(render_nuxt_data(&data).1.matches("word").count(), 2000);
    }

    #[test]
    fn generated_links_require_permitted_schemes() {
        for json in [
            r#"{"@type":"Product","name":"Widget","offers":{"price":"10","url":"data:text/html,evil"}}"#,
            r#"{"@type":"ItemList","itemListElement":[{"item":{"name":"One","url":"javascript:evil"}},{"name":"Two"}]}"#,
        ] {
            let out = extract_json_ld_to_html(&[json.into()], false).unwrap();
            assert!(!out.html.contains("href="));
        }
        let out=extract_feed_to_html(r#"<feed><title>News</title><entry><title>Item</title><link href="vbscript:evil"/></entry></feed>"#).unwrap();
        assert!(!out.html.contains("href="));
        let mut out = String::new();
        let v = serde_json::json!(["$","a",{"href":"javascript:evil","src":"data:evil"},"ok"]);
        render_flight_element(v.as_array().unwrap(), &mut out, &mut String::new(), 0);
        assert!(!out.contains("href=") && !out.contains("src="));
    }
}
