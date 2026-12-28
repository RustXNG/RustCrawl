use std::collections::BTreeSet;
use std::sync::LazyLock;
use std::time::Duration;

use chrono::{DateTime, Utc};
use quick_xml::{Reader, events::Event};
use regex::Regex;
use reqwest::{Client, RequestBuilder};
use serde::Deserialize;
use serde_json::Value;
use url::Url;

use super::judge::FailKind;
use super::waf::{WafVendor, assess_response};

const USER_AGENT: &str = concat!("RustCrawl/", env!("CARGO_PKG_VERSION"));
const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_COMMENTS: usize = 100;
const MAX_DEPTH: usize = 12;
const X_MIRRORS: [&str; 2] = ["https://api.fxtwitter.com", "https://api.vxtwitter.com"];
const REDDIT_ORIGIN: &str = "https://old.reddit.com";
const REDDIT_LIMIT: &str = "100";
const REDDIT_PREVIEW_AGENTS: [&str; 3] = [
    "Twitterbot/1.0",
    "facebookexternalhit/1.1",
    "Discordbot/2.0",
];
type ReadError = (FailKind, String);
type ReadResult<T = SiteReadResult> = Result<T, ReadError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SiteRoute {
    Reader(&'static str),
    DirectRefuse {
        kind: FailKind,
        reason: &'static str,
    },
    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteReadResult {
    pub title: String,
    pub author: String,
    pub published: String,
    pub markdown: String,
    pub text: String,
    pub source: &'static str,
    pub links: Vec<String>,
    pub truncated_note: Option<String>,
}

pub fn route_site(url: &str) -> SiteRoute {
    parse_public_url(url)
        .as_ref()
        .map_or(SiteRoute::None, classify)
}

fn parse_public_url(raw: &str) -> Option<Url> {
    Url::parse(raw).ok().filter(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none()
            && url.host_str().is_some_and(is_public_host)
    })
}

/// Rejects loopback and non-global literals so a reader never fetches them.
fn is_public_host(host: &str) -> bool {
    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".localhost") {
        return false;
    }
    let bare = lower.trim_start_matches('[').trim_end_matches(']');
    match bare.parse::<std::net::IpAddr>() {
        Ok(ip) => crate::net::is_public_ip(ip),
        Err(_) => true,
    }
}

fn classify(url: &Url) -> SiteRoute {
    use SiteRoute::{DirectRefuse, None, Reader};

    let host = url.host_str().unwrap_or_default();
    let path: Vec<_> = url.path().trim_matches('/').split('/').collect();
    let unsupported = |reason| DirectRefuse {
        kind: FailKind::UnsupportedType,
        reason,
    };
    match (host, path.as_slice()) {
        (
            "x.com" | "www.x.com" | "mobile.x.com" | "twitter.com" | "www.twitter.com"
            | "mobile.twitter.com",
            path,
        ) => match path {
            ["search", ..] | ["i", "lists", ..] => {
                unsupported("X search and lists have no public reader")
            }
            ["i", "article", ..] => DirectRefuse {
                kind: FailKind::Blocked,
                reason: "X article requires access on X",
            },
            [_, "status", id, ..] | ["i", "web", "status", id, ..] if digits(id) => Reader("x"),
            [user] if x_profile_path(user) => Reader("x"),
            _ => None,
        },
        (
            "reddit.com" | "www.reddit.com" | "old.reddit.com" | "np.reddit.com" | "m.reddit.com",
            path,
        ) => match path {
            ["search", ..] | ["r", _, "search", ..] => {
                unsupported("Reddit search has no public reader")
            }
            ["comments", id, ..] | ["r", _, "comments", id, ..] if token(id) => Reader("reddit"),
            ["r", name] | ["user" | "u", name] if token(name) => Reader("reddit"),
            ["r", name, "wiki", ..] if token(name) => Reader("reddit"),
            _ => None,
        },
        ("redd.it", [id]) if token(id) => Reader("reddit"),
        ("bsky.app" | "www.bsky.app", ["profile", actor]) if !actor.is_empty() => Reader("bluesky"),
        ("bsky.app" | "www.bsky.app", ["profile", actor, "post", key])
            if !actor.is_empty() && !key.is_empty() =>
        {
            Reader("bluesky")
        }
        ("www.youtube.com" | "youtube.com" | "m.youtube.com" | "youtu.be", _)
            if video_id(url).is_some() =>
        {
            Reader("youtube")
        }
        (host, ["questions" | "q" | "a" | "answers", id, ..])
            if stack_site(host).is_some() && digits(id) =>
        {
            Reader("stackexchange")
        }
        ("www.npmjs.com" | "npmjs.com", ["package", name, ..]) if !name.is_empty() => Reader("npm"),
        ("www.jma.go.jp", ["bosai", "forecast" | "amedas", ..]) => Reader("jma"),
        ("www3.nhk.or.jp" | "www.nhk.or.jp" | "nhk.or.jp" | "news.web.nhk", _)
            if url.path() == "/"
                || url.path().contains("/news/")
                || url.path().starts_with("/newsweb/") =>
        {
            Reader("nhk")
        }
        ("laws.e-gov.go.jp" | "elaws.e-gov.go.jp", _) if law_id(url).is_some() => Reader("egov"),
        ("github.com" | "www.github.com", [owner, repo]) if token(owner) && token(repo) => {
            Reader("github")
        }
        ("github.com" | "www.github.com", [owner, repo, "blob", _, _, ..])
            if token(owner) && token(repo) =>
        {
            Reader("github")
        }
        ("github.com" | "www.github.com", [owner, repo, "issues" | "pull", id, ..])
            if token(owner) && token(repo) && digits(id) =>
        {
            Reader("github")
        }
        ("news.ycombinator.com", ["item"])
            if url
                .query_pairs()
                .any(|(key, value)| key == "id" && digits(&value)) =>
        {
            Reader("hacker_news")
        }
        (host, ["wiki", article, ..]) if wikipedia_host(host).is_some() && !article.is_empty() => {
            Reader("wikipedia")
        }
        _ => None,
    }
}

fn digits(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|c| c.is_ascii_digit())
}

fn token(value: &str) -> bool {
    !value.is_empty()
        && !matches!(value, "." | "..")
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
}

/// Checks whether an X path segment names a public profile rather than an app route.
fn x_profile_path(user: &str) -> bool {
    token(user)
        && !matches!(
            user,
            "i" | "home"
                | "explore"
                | "search"
                | "notifications"
                | "messages"
                | "settings"
                | "compose"
                | "jobs"
                | "login"
                | "logout"
                | "signup"
                | "tos"
                | "privacy"
        )
}

fn stack_site(host: &str) -> Option<&str> {
    let first = host.split('.').next()?;
    if host.ends_with(".stackexchange.com")
        || matches!(
            host,
            "stackoverflow.com"
                | "serverfault.com"
                | "superuser.com"
                | "askubuntu.com"
                | "mathoverflow.net"
                | "stackapps.com"
                | "meta.stackoverflow.com"
                | "pt.stackoverflow.com"
                | "es.stackoverflow.com"
                | "ru.stackoverflow.com"
                | "ja.stackoverflow.com"
        )
    {
        Some(host)
    } else if first == "www" {
        stack_site(host.strip_prefix("www.")?)
    } else {
        None
    }
}

fn wikipedia_host(host: &str) -> Option<String> {
    let prefix = host.strip_suffix(".wikipedia.org")?;
    let lang = prefix.strip_suffix(".m").unwrap_or(prefix);
    (!lang.is_empty() && lang != "www" && lang.bytes().all(|c| c.is_ascii_lowercase() || c == b'-'))
        .then(|| format!("{lang}.wikipedia.org"))
}

pub async fn read_site(client: &Client, url: &str, timeout_ms: u64) -> Option<ReadResult> {
    let url = parse_public_url(url)?;
    let reader = match classify(&url) {
        SiteRoute::None => return None,
        SiteRoute::DirectRefuse { kind, reason } => return Some(Err((kind, reason.into()))),
        SiteRoute::Reader(reader) => reader,
    };
    let run = async {
        let result = match reader {
            "x" => x_post(client, &url).await,
            "reddit" => reddit(client, &url).await,
            "bluesky" => bluesky(client, &url).await,
            "youtube" => {
                let html = body(get(client, url.clone())).await?;
                extract_youtube_from_html(&html, url.as_str()).ok_or_else(|| {
                    wall_error(&url, 200, &[], &html)
                        .unwrap_or_else(|| no_content("YouTube returned no playable video data"))
                })
            }
            "stackexchange" => stackexchange(client, &url).await,
            "npm" => npm(client, &url).await,
            "jma" => jma(client, &url).await,
            "nhk" => nhk(client, &url).await,
            "egov" => egov(client, &url).await,
            "github" => github(client, &url).await,
            "hacker_news" => hacker_news(client, &url).await,
            "wikipedia" => wikipedia(client, &url).await,
            _ => return Err((FailKind::UnsupportedType, "Unknown site reader".into())),
        }?;
        if result.text.trim().is_empty() {
            return Err((
                FailKind::Empty,
                "Public endpoint returned no readable content".into(),
            ));
        }
        Ok(result)
    };
    Some(
        tokio::time::timeout(Duration::from_millis(timeout_ms), run)
            .await
            .unwrap_or_else(|_| Err((FailKind::Timeout, "Site reader timed out".into()))),
    )
}

fn get(client: &Client, url: Url) -> RequestBuilder {
    client
        .get(url)
        .header(reqwest::header::USER_AGENT, USER_AGENT)
}

fn endpoint(origin: &str, segments: &[&str]) -> Url {
    let mut url = Url::parse(origin).expect("fixed HTTPS endpoint");
    url.path_segments_mut()
        .expect("HTTPS URL has a path")
        .pop_if_empty()
        .extend(segments);
    url
}

fn decoded(segment: &str) -> String {
    // Preserve literal query delimiters when decoding a path segment.
    let escaped = format!("value={}", segment.replace('+', "%2B").replace('&', "%26"));
    url::form_urlencoded::parse(escaped.as_bytes())
        .next()
        .map_or_else(String::new, |(_, value)| value.into_owned())
}

fn parts(url: &Url) -> Vec<String> {
    url.path()
        .trim_matches('/')
        .split('/')
        .map(decoded)
        .collect()
}

fn request_error(error: reqwest::Error) -> ReadError {
    let kind = if error.is_timeout() {
        FailKind::Timeout
    } else {
        FailKind::NetworkError
    };
    (kind, error.without_url().to_string())
}

fn wall_error(
    url: &Url,
    status: u16,
    headers: &[(String, String)],
    body: &str,
) -> Option<ReadError> {
    let wall = assess_response(url.as_str(), status, headers, body, "");
    let kind = if wall.is_login_wall {
        FailKind::LoginRequired
    } else if wall.vendor != WafVendor::None {
        FailKind::Blocked
    } else {
        return None;
    };
    Some((kind, wall.signal.into()))
}

async fn body(request: RequestBuilder) -> ReadResult<String> {
    let mut response = request.send().await.map_err(request_error)?;
    let status = response.status();
    let headers = response
        .headers()
        .iter()
        .filter_map(|(name, value)| Some((name.to_string(), value.to_str().ok()?.to_owned())))
        .collect::<Vec<_>>();
    let location = status
        .is_redirection()
        .then(|| response.headers().get(reqwest::header::LOCATION))
        .flatten()
        .and_then(|value| response.url().join(value.to_str().ok()?).ok());
    if let Some(error) = wall_error(response.url(), status.as_u16(), &headers, "")
        .or_else(|| wall_error(location.as_ref()?, status.as_u16(), &[], ""))
    {
        return Err(error);
    }
    if !status.is_success() {
        let kind = match status.as_u16() {
            401 => FailKind::LoginRequired,
            403 if response
                .headers()
                .get("x-ratelimit-remaining")
                .is_some_and(|v| v == "0") =>
            {
                FailKind::RateLimited
            }
            403 | 451 => FailKind::Blocked,
            404 | 410 => FailKind::NotFound,
            408 | 504 => FailKind::Timeout,
            429 => FailKind::RateLimited,
            _ => FailKind::NetworkError,
        };
        return Err((kind, format!("Public endpoint returned HTTP {status}")));
    }
    if response
        .content_length()
        .is_some_and(|bytes| bytes > MAX_BYTES as u64)
    {
        return Err((
            FailKind::UnsupportedType,
            "Public response exceeds the reader size limit".into(),
        ));
    }
    let mut result = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(request_error)? {
        if result.len() + chunk.len() > MAX_BYTES {
            return Err((
                FailKind::UnsupportedType,
                "Public response exceeds the reader size limit".into(),
            ));
        }
        result.extend_from_slice(&chunk);
    }
    String::from_utf8(result).map_err(|_| {
        (
            FailKind::UnsupportedType,
            "Public response is not UTF-8".into(),
        )
    })
}

async fn json(client: &Client, url: Url) -> ReadResult<Value> {
    let payload =
        body(get(client, url.clone()).header(reqwest::header::ACCEPT, "application/json")).await?;
    serde_json::from_str(&payload).map_err(|_| {
        wall_error(&url, 200, &[], &payload).unwrap_or_else(|| {
            (
                FailKind::UnsupportedType,
                "Public endpoint did not return JSON".into(),
            )
        })
    })
}

fn no_content(message: &str) -> ReadError {
    (FailKind::Empty, message.into())
}

fn field<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

fn at<'a>(value: &'a Value, pointer: &str) -> &'a str {
    value.pointer(pointer).and_then(Value::as_str).unwrap_or("")
}

fn array(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn clean_html(html: &str) -> String {
    static NEW_LINE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)<br\s*/?>|</(?:p|div|li|pre|blockquote|h[1-6])\s*>").unwrap()
    });
    static HIDDEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?is)<!--.*?-->|<(?:script|style)\b[^>]*>.*?</(?:script|style)\s*>").unwrap()
    });
    static TAGS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<[!/a-zA-Z][^>]*>").unwrap());
    static ENTITY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"&(?:#[xX][0-9a-fA-F]+|#[0-9]+|[a-zA-Z][a-zA-Z0-9]+);").unwrap()
    });

    let html = HIDDEN.replace_all(html, "");
    let html = NEW_LINE.replace_all(&html, "\n");
    let html = TAGS.replace_all(&html, "");
    ENTITY
        .replace_all(&html, |caps: &regex::Captures<'_>| {
            let entity = &caps[0];
            match entity {
                "&nbsp;" => " ".into(),
                "&rsquo;" => "’".into(),
                "&ldquo;" => "“".into(),
                "&rdquo;" => "”".into(),
                "&ndash;" => "–".into(),
                "&mdash;" => "—".into(),
                _ => quick_xml::escape::unescape(entity)
                    .map_or_else(|_| entity.to_owned(), |s| s.into_owned()),
            }
        })
        .trim()
        .to_owned()
}

fn result(
    source: &'static str,
    title: &str,
    author: &str,
    published: &str,
    text: &str,
) -> SiteReadResult {
    let text = text.trim();
    SiteReadResult {
        title: title.trim().into(),
        author: author.trim().into(),
        published: published.trim().into(),
        markdown: if title.trim().is_empty() {
            text.into()
        } else {
            format!("# {}\n\n{text}", title.trim())
        },
        text: text.into(),
        source,
        links: Vec::new(),
        truncated_note: None,
    }
}

fn with_origin(mut result: SiteReadResult, url: &Url) -> SiteReadResult {
    if !result.links.iter().any(|link| link == url.as_str()) {
        result.links.insert(0, url.to_string());
    }
    result
}

fn public_link(result: &mut SiteReadResult, link: &str) {
    if parse_public_url(link).is_some() && !result.links.iter().any(|existing| existing == link) {
        result.links.push(link.into());
    }
}

fn add_section(result: &mut SiteReadResult, heading: &str, text: &str) {
    let text = text.trim();
    if !text.is_empty() {
        result
            .markdown
            .push_str(&format!("\n\n## {heading}\n\n{text}"));
        if !result.text.is_empty() {
            result.text.push_str("\n\n");
        }
        result.text.push_str(text);
    }
}

fn unix_time(value: &Value, key: &str) -> String {
    let seconds = value.get(key).and_then(Value::as_f64).unwrap_or_default();
    if seconds <= 0.0 {
        return String::new();
    }
    DateTime::<Utc>::from_timestamp(seconds as i64, 0)
        .map_or_else(String::new, |date| date.to_rfc3339())
}

fn run_text(value: &Value) -> String {
    value.get("simpleText").and_then(Value::as_str).map_or_else(
        || {
            array(&value["runs"])
                .iter()
                .map(|run| field(run, "text"))
                .collect()
        },
        str::to_owned,
    )
}

async fn x_post(client: &Client, url: &Url) -> ReadResult {
    let path = parts(url);
    let segments = path.iter().map(String::as_str).collect::<Vec<_>>();
    match segments.as_slice() {
        ["i", "web", "status", id, ..] if digits(id) => x_status(client, url, "i", id).await,
        [user, "status", id, ..] if digits(id) => x_status(client, url, user, id).await,
        [user] if x_profile_path(user) => x_profile(client, url, user).await,
        _ => Err((
            FailKind::InvalidUrl,
            "X status or profile is missing".into(),
        )),
    }
}

async fn x_status(client: &Client, url: &Url, user: &str, id: &str) -> ReadResult {
    let user = if user.is_empty() { "i" } else { user };
    // Mirrors share one payload shape; the second entry covers a mirror outage.
    for host in X_MIRRORS {
        let Ok(data) = json(client, endpoint(host, &[user, "status", id])).await else {
            continue;
        };
        if let Some(tweet) = data.get("tweet").filter(|tweet| tweet.is_object()) {
            return Ok(with_origin(x_tweet_result(tweet), url));
        }
    }
    x_oembed(client, url, id).await
}

async fn x_profile(client: &Client, url: &Url, user: &str) -> ReadResult {
    let mut last = None;
    for host in X_MIRRORS {
        match json(client, endpoint(host, &[user])).await {
            Ok(data) => {
                if let Some(profile) = data.get("user").filter(|profile| profile.is_object()) {
                    return Ok(with_origin(x_profile_result(profile), url));
                }
                last = Some(no_content("X profile is missing"));
            }
            Err(error) => last = Some(error),
        }
    }
    Err(last.unwrap_or_else(|| no_content("X profile is missing")))
}

/// Renders one mirror tweet payload: author, timestamp, body, quote, media.
fn x_tweet_result(tweet: &Value) -> SiteReadResult {
    let author = x_author_label(tweet);
    let published = x_published(tweet);
    let body = field(tweet, "text");
    let metrics = x_metrics(tweet);
    let mut blocks = Vec::new();
    if !published.is_empty() {
        blocks.push(format!("Posted: {published}"));
    }
    if !metrics.is_empty() {
        blocks.push(format!("Metrics: {metrics}"));
    }
    if !body.is_empty() {
        blocks.push(body.into());
    }
    let title = if author.is_empty() {
        "X post"
    } else {
        author.as_str()
    };
    let mut output = result("x", title, &author, &published, &blocks.join("\n\n"));
    let handle = at(tweet, "/author/screen_name");
    if !handle.is_empty() {
        public_link(&mut output, &format!("https://x.com/{handle}"));
    }
    if let Some(quoted) = x_quoted(tweet) {
        add_section(&mut output, "Quoted post", &quoted);
    }
    let media = x_media(tweet);
    add_section(
        &mut output,
        "Media",
        &media
            .iter()
            .map(|(line, _)| line.as_str())
            .collect::<Vec<_>>()
            .join("\n\n"),
    );
    for (_, link) in &media {
        public_link(&mut output, link);
    }
    let mut notes = Vec::new();
    if !field(tweet, "replying_to").is_empty() {
        notes.push("Earlier posts in the thread are omitted.");
    }
    let tail = body.trim_end();
    if tail.ends_with('…') || tail.ends_with("...") {
        notes.push("The post body appears truncated.");
    }
    if !notes.is_empty() {
        output.truncated_note = Some(notes.join(" "));
    }
    output
}

fn x_profile_result(profile: &Value) -> SiteReadResult {
    let handle = field(profile, "screen_name");
    let name = field(profile, "name");
    let mut blocks = Vec::new();
    if !handle.is_empty() {
        blocks.push(format!("@{handle}"));
    }
    let description = field(profile, "description");
    if !description.is_empty() {
        blocks.push(description.into());
    }
    let stats = [("followers", "followers"), ("following", "following")]
        .into_iter()
        .filter_map(|(key, label)| {
            profile
                .get(key)
                .and_then(Value::as_u64)
                .map(|count| format!("{count} {label}"))
        })
        .collect::<Vec<_>>();
    let posts = profile
        .get("tweets")
        .and_then(Value::as_u64)
        .map(|count| format!("{count} posts"));
    let stats = stats.into_iter().chain(posts).collect::<Vec<_>>();
    if !stats.is_empty() {
        blocks.push(format!("Stats: {}", stats.join(" · ")));
    }
    for (key, label) in [("location", "Location"), ("joined", "Joined")] {
        let value = field(profile, key);
        if !value.is_empty() {
            blocks.push(format!("{label}: {value}"));
        }
    }
    let website = profile.get("website").map_or("", |value| {
        value.as_str().unwrap_or_else(|| at(value, "/url"))
    });
    if !website.is_empty() {
        blocks.push(format!("Website: {website}"));
    }
    let title = if name.is_empty() {
        if handle.is_empty() {
            "X profile"
        } else {
            handle
        }
    } else {
        name
    };
    let mut output = result(
        "x",
        title,
        handle,
        field(profile, "joined"),
        &blocks.join("\n\n"),
    );
    public_link(&mut output, website);
    output
}

fn x_author_label(value: &Value) -> String {
    let name = at(value, "/author/name");
    let handle = at(value, "/author/screen_name");
    match (name.is_empty(), handle.is_empty()) {
        (false, false) => format!("{name} (@{handle})"),
        (false, true) => name.into(),
        (true, false) => format!("@{handle}"),
        (true, true) => String::new(),
    }
}

fn x_published(value: &Value) -> String {
    let stamped = unix_time(value, "created_timestamp");
    if stamped.is_empty() {
        field(value, "created_at").into()
    } else {
        stamped
    }
}

fn x_metrics(value: &Value) -> String {
    [("replies", "replies"), ("retweets", "reposts")]
        .into_iter()
        .chain([("likes", "likes"), ("views", "views")])
        .filter_map(|(key, label)| {
            value
                .get(key)
                .and_then(Value::as_u64)
                .map(|count| format!("{count} {label}"))
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

/// Returns `(markdown line, link)` for each distinct attachment of a tweet.
fn x_media(value: &Value) -> Vec<(String, String)> {
    let mut seen = BTreeSet::new();
    array(&value["media"]["all"])
        .iter()
        .filter_map(|item| {
            let link = field(item, "url");
            // Only absolute HTTP(S) targets are renderable as markdown links.
            if !link.starts_with("http://") && !link.starts_with("https://") {
                return None;
            }
            if !seen.insert(link) {
                return None;
            }
            let alt = field(item, "altText");
            let label = if alt.is_empty() {
                field(item, "type")
            } else {
                alt
            };
            let label = if label.is_empty() { "media" } else { label };
            let label = escape_markdown_label(label);
            let line = if field(item, "type") == "photo" {
                format!("![{label}]({link})")
            } else {
                format!("[{label}]({link})")
            };
            Some((line, link.into()))
        })
        .collect()
}

/// Escapes the characters that would otherwise end or nest a markdown link.
fn escape_markdown_label(label: &str) -> String {
    let mut escaped = String::with_capacity(label.len());
    for ch in label.chars() {
        if matches!(ch, '[' | ']' | '(' | ')') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

fn x_quoted(tweet: &Value) -> Option<String> {
    let quote = tweet.get("quote").filter(|quote| quote.is_object())?;
    let author = x_author_label(quote);
    let published = x_published(quote);
    let body = field(quote, "text");
    let mut blocks = Vec::new();
    if !author.is_empty() {
        blocks.push(if published.is_empty() {
            author
        } else {
            format!("{author} · {published}")
        });
    }
    if !body.is_empty() {
        blocks.push(body.into());
    }
    blocks.extend(x_media(quote).into_iter().map(|(line, _)| line));
    (!blocks.is_empty()).then(|| x_blockquote(&blocks.join("\n\n")))
}

fn x_blockquote(body: &str) -> String {
    body.lines()
        .map(|line| {
            if line.is_empty() {
                ">".to_owned()
            } else {
                format!("> {line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

async fn x_oembed(client: &Client, url: &Url, id: &str) -> ReadResult {
    let mut endpoint = Url::parse("https://publish.twitter.com/oembed").expect("fixed URL");
    endpoint
        .query_pairs_mut()
        .append_pair("url", &format!("https://twitter.com/i/status/{id}"))
        .append_pair("omit_script", "true")
        .append_pair("hide_thread", "false");
    let data = json(client, endpoint).await?;
    let html = field(&data, "html");
    static POST_BODY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)<p\b[^>]*>(.*?)</p>").unwrap());
    let text: Vec<_> = POST_BODY
        .captures_iter(html)
        .map(|c| clean_html(&c[1]))
        .collect();
    let author = field(&data, "author_name");
    let mut output = result(
        "x",
        &format!("Post by {author}"),
        author,
        "",
        &text.join("\n\n"),
    );
    public_link(&mut output, field(&data, "author_url"));
    Ok(with_origin(output, url))
}

fn reply_lines(
    roots: &[Value],
    children: impl Fn(&Value) -> &[Value],
    mut render: impl FnMut(&Value) -> Option<String>,
) -> (String, bool) {
    let mut stack: Vec<_> = roots.iter().rev().map(|value| (value, 0)).collect();
    let mut lines = Vec::new();
    let mut truncated = false;
    while let Some((reply, depth)) = stack.pop() {
        if lines.len() >= MAX_COMMENTS || depth >= MAX_DEPTH {
            truncated = true;
            continue;
        }
        if let Some(line) = render(reply) {
            let indent = "  ".repeat(depth);
            let line = line.replace('\n', &format!("\n{indent}  "));
            lines.push(format!("{indent}- {line}"));
        }
        stack.extend(children(reply).iter().rev().map(|child| (child, depth + 1)));
    }
    (lines.join("\n"), truncated)
}

async fn bluesky(client: &Client, url: &Url) -> ReadResult {
    let parts = parts(url);
    let actor = &parts[1];
    let root = "https://public.api.bsky.app/xrpc/";
    if parts.len() == 2 {
        let mut api = endpoint(root, &["app.bsky.actor.getProfile"]);
        api.query_pairs_mut().append_pair("actor", actor);
        let data = json(client, api).await?;
        let handle = field(&data, "handle");
        if handle.is_empty() {
            return Err(no_content("Bluesky profile is missing"));
        }
        let name = field(&data, "displayName");
        let text = format!("@{handle}\n\n{}", field(&data, "description"));
        return Ok(with_origin(
            result(
                "bluesky",
                if name.is_empty() { handle } else { name },
                handle,
                field(&data, "createdAt"),
                &text,
            ),
            url,
        ));
    }
    let did = if actor.starts_with("did:") {
        actor.clone()
    } else {
        let mut api = endpoint(root, &["app.bsky.actor.getProfile"]);
        api.query_pairs_mut().append_pair("actor", actor);
        field(&json(client, api).await?, "did").to_owned()
    };
    if !did.starts_with("did:") {
        return Err(no_content("Bluesky profile has no DID"));
    }
    let mut api = endpoint(root, &["app.bsky.feed.getPostThread"]);
    api.query_pairs_mut()
        .append_pair(
            "uri",
            &format!("at://{did}/app.bsky.feed.post/{}", parts[3]),
        )
        .append_pair("depth", "8")
        .append_pair("parentHeight", "8");
    let data = json(client, api).await?;
    let thread = &data["thread"];
    if thread["blocked"].as_bool() == Some(true) {
        return Err((FailKind::Blocked, "Bluesky post is blocked".into()));
    }
    if thread["notFound"].as_bool() == Some(true) {
        return Err((FailKind::NotFound, "Bluesky post was not found".into()));
    }
    let post = &thread["post"];
    let author = at(post, "/author/handle");
    let post_text = bsky_text(post);
    let mut output = result(
        "bluesky",
        &format!("Post by @{author}"),
        author,
        at(post, "/record/createdAt"),
        &post_text,
    );
    let mut parents = Vec::new();
    let mut parent = &thread["parent"];
    while !parent.is_null() && parents.len() < MAX_DEPTH {
        if let Some(line) = bsky_reply(parent) {
            parents.push(line);
        }
        parent = &parent["parent"];
    }
    parents.reverse();
    add_section(&mut output, "Earlier posts", &parents.join("\n\n"));
    let (replies, truncated) = reply_lines(
        array(&thread["replies"]),
        |value| array(&value["replies"]),
        bsky_reply,
    );
    add_section(&mut output, "Replies", &replies);
    if truncated
        || thread["post"]["replyCount"].as_u64().unwrap_or(0)
            > array(&thread["replies"]).len() as u64
    {
        output.truncated_note = Some("Some Bluesky replies were omitted".into());
    }
    public_link(&mut output, at(post, "/embed/external/uri"));
    Ok(with_origin(output, url))
}

fn bsky_text(post: &Value) -> String {
    let text = at(post, "/record/text");
    if text.is_empty() {
        at(post, "/embed/external/title").into()
    } else {
        text.into()
    }
}

fn bsky_reply(reply: &Value) -> Option<String> {
    let post = &reply["post"];
    let text = bsky_text(post);
    (!text.is_empty()).then(|| format!("@{}: {text}", at(post, "/author/handle")))
}

async fn reddit(client: &Client, url: &Url) -> ReadResult {
    let api = reddit_api(url);
    let data = reddit_json(client, api).await?;
    Ok(with_origin(reddit_page(&data, url)?, url))
}

/// Maps a public Reddit page onto its `.json` mirror on old.reddit.com.
fn reddit_api(url: &Url) -> Url {
    let path = parts(url);
    let segments = path.iter().map(String::as_str).collect::<Vec<_>>();
    let target = match segments.as_slice() {
        [id] if url.host_str() == Some("redd.it") && token(id) => format!("/comments/{id}"),
        _ => url.path().trim_end_matches('/').to_owned(),
    };
    let mut api = Url::parse(REDDIT_ORIGIN).expect("fixed origin");
    api.set_path(&format!("{target}.json"));
    api.query_pairs_mut()
        .append_pair("limit", REDDIT_LIMIT)
        .append_pair("raw_json", "1");
    api
}

/// Fetches Reddit JSON, rotating the preview agents Reddit throttles least.
async fn reddit_json(client: &Client, api: Url) -> ReadResult<Value> {
    let mut last = None;
    for agent in REDDIT_PREVIEW_AGENTS {
        let request = client
            .get(api.clone())
            .header(reqwest::header::USER_AGENT, agent)
            .header(reqwest::header::ACCEPT, "application/json");
        match body(request).await {
            Ok(payload) => match serde_json::from_str::<Value>(&payload) {
                Ok(value) => return Ok(value),
                Err(_) => {
                    last = Some(wall_error(&api, 200, &[], &payload).unwrap_or_else(|| {
                        (
                            FailKind::UnsupportedType,
                            "Public endpoint did not return JSON".into(),
                        )
                    }));
                }
            },
            Err(error) => last = Some(error),
        }
    }
    Err(last.unwrap_or_else(|| no_content("Reddit returned no JSON payload")))
}

fn reddit_page(data: &Value, url: &Url) -> ReadResult {
    if let Some(listings) = data.as_array() {
        return reddit_post(listings);
    }
    if data.get("kind").and_then(Value::as_str) == Some("wikipage") {
        return reddit_wiki(data, url);
    }
    reddit_listing(data, url)
}

fn reddit_post(listings: &[Value]) -> ReadResult {
    let post = listings
        .first()
        .and_then(|listing| listing.pointer("/data/children/0/data"))
        .ok_or_else(|| no_content("Reddit post is missing"))?;
    let title = field(post, "title");
    if title.trim().is_empty() {
        return Err(no_content("Reddit post has no title"));
    }
    let published = unix_time(post, "created_utc");
    let body = field(post, "selftext");
    let link = field(post, "url");
    let mut blocks = Vec::new();
    let byline = reddit_byline(post);
    if !byline.is_empty() {
        blocks.push(byline);
    }
    if !published.is_empty() {
        blocks.push(format!("Posted: {published}"));
    }
    if !body.is_empty() {
        blocks.push(body.into());
    } else if !link.is_empty() {
        blocks.push(link.into());
    }
    let mut output = result(
        "reddit",
        title,
        field(post, "author"),
        &published,
        &blocks.join("\n\n"),
    );
    public_link(&mut output, link);
    let roots = listings
        .get(1)
        .and_then(|listing| listing.pointer("/data/children"))
        .map_or(&[][..], array);
    let (comments, shown, omitted) = reddit_thread(roots);
    add_section(&mut output, "Comments", &comments);
    if omitted > 0 {
        output.truncated_note = Some(format!(
            "Showing {shown} comments ({omitted} additional replies omitted)."
        ));
    }
    Ok(output)
}

fn reddit_wiki(data: &Value, url: &Url) -> ReadResult {
    let page = &data["data"];
    let content = field(page, "content_md");
    if content.trim().is_empty() {
        return Err(no_content("Reddit wiki page is empty"));
    }
    let path = parts(url);
    let last = path.last().map(String::as_str).unwrap_or("Wiki");
    let title = field(page, "title");
    Ok(result(
        "reddit",
        if title.trim().is_empty() { last } else { title },
        "",
        &unix_time(page, "revision_date"),
        content,
    ))
}

fn reddit_listing(data: &Value, url: &Url) -> ReadResult {
    let path = parts(url);
    let title = match path.as_slice() {
        [section, name, ..] if *section == "r" => format!("r/{name}"),
        [section, name] if matches!(section.as_str(), "u" | "user") => format!("u/{name}"),
        _ => "Reddit".to_owned(),
    };
    let mut lines = Vec::new();
    let mut links = Vec::new();
    for entry in data.pointer("/data/children").map_or(&[][..], array) {
        let post = &entry["data"];
        let text = ["title", "body", "selftext"]
            .iter()
            .map(|key| field(post, key))
            .find(|text| !text.is_empty())
            .unwrap_or("");
        if text.is_empty() {
            continue;
        }
        let mut meta = Vec::new();
        if let Some(score) = post.get("score").and_then(Value::as_i64) {
            meta.push(format!("{score} points"));
        }
        if let Some(count) = post.get("num_comments").and_then(Value::as_u64) {
            meta.push(format!("{count} comments"));
        }
        if meta.is_empty() {
            lines.push(format!("- {text}"));
        } else {
            lines.push(format!("- {text}\n  {}", meta.join(" · ")));
        }
        let permalink = field(post, "permalink");
        if permalink.starts_with('/') {
            links.push(format!("https://www.reddit.com{permalink}"));
        }
    }
    let mut output = result("reddit", &title, "", "", &lines.join("\n"));
    if !data["data"]["after"].is_null() {
        output.truncated_note = Some("Only the first page of Reddit entries is included".into());
    }
    for link in links {
        public_link(&mut output, &link);
    }
    Ok(output)
}

fn reddit_byline(post: &Value) -> String {
    let mut parts = Vec::new();
    let subreddit = field(post, "subreddit");
    if !subreddit.is_empty() {
        parts.push(format!("r/{subreddit}"));
    }
    let author = field(post, "author");
    if !author.is_empty() {
        parts.push(format!("u/{author}"));
    }
    if let Some(score) = post.get("score").and_then(Value::as_i64) {
        parts.push(format!("{score} points"));
    }
    if let Some(count) = post.get("num_comments").and_then(Value::as_u64) {
        parts.push(format!("{count} comments"));
    }
    parts.join(" · ")
}

/// Flattens the comment tree and reports how many replies were left out.
fn reddit_thread(roots: &[Value]) -> (String, usize, u64) {
    let mut stack = roots
        .iter()
        .rev()
        .map(|node| (node, 0usize))
        .collect::<Vec<_>>();
    let mut lines = Vec::new();
    let mut shown = 0usize;
    let mut omitted = 0u64;
    while let Some((node, depth)) = stack.pop() {
        if field(node, "kind") == "more" {
            let data = &node["data"];
            // `count` covers deep threads; the id list is the fallback Reddit uses.
            let count = data
                .get("count")
                .and_then(Value::as_u64)
                .unwrap_or_else(|| {
                    u64::try_from(array(&data["children"]).len()).unwrap_or(u64::MAX)
                });
            omitted = omitted.saturating_add(count.max(1));
            continue;
        }
        if shown >= MAX_COMMENTS || depth >= MAX_DEPTH {
            omitted = omitted.saturating_add(1);
            // Keep walking so every dropped reply is counted, not just the parent.
            stack.extend(
                reddit_children(node)
                    .iter()
                    .rev()
                    .map(|child| (child, depth + 1)),
            );
            continue;
        }
        if let Some(line) = reddit_comment(node) {
            let indent = "  ".repeat(depth);
            let line = line.replace('\n', &format!("\n{indent}  "));
            lines.push(format!("{indent}- {line}"));
            shown += 1;
        }
        stack.extend(
            reddit_children(node)
                .iter()
                .rev()
                .map(|child| (child, depth + 1)),
        );
    }
    (lines.join("\n"), shown, omitted)
}

fn reddit_children(value: &Value) -> &[Value] {
    value
        .pointer("/data/replies/data/children")
        .map_or(&[], array)
}

fn reddit_comment(value: &Value) -> Option<String> {
    let data = &value["data"];
    let text = field(data, "body");
    (!text.is_empty() && !matches!(text, "[deleted]" | "[removed]"))
        .then(|| format!("u/{}: {text}", field(data, "author")))
}

fn video_id(url: &Url) -> Option<String> {
    let path = parts(url);
    let id = match (url.host_str()?, path.as_slice()) {
        ("youtu.be", [id]) => id.clone(),
        ("youtube.com" | "www.youtube.com" | "m.youtube.com", [part, id])
            if matches!(part.as_str(), "shorts" | "live" | "embed") =>
        {
            id.clone()
        }
        ("youtube.com" | "www.youtube.com" | "m.youtube.com", [part]) if part == "watch" => url
            .query_pairs()
            .find(|(key, _)| key == "v")?
            .1
            .into_owned(),
        _ => return None,
    };
    (id.len() == 11
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')))
    .then_some(id)
}

fn embedded_json(html: &str, name: &str) -> Option<Value> {
    html.match_indices(name).find_map(|(offset, _)| {
        let tail = html[offset + name.len()..].trim_start();
        let tail = tail.strip_prefix(['"', '\'']).unwrap_or(tail);
        let tail = tail.strip_prefix(']').unwrap_or(tail).trim_start();
        let mut payload = tail.strip_prefix(['=', ':'])?.trim_start();
        if payload.starts_with("JSON.parse(") {
            payload = payload.trim_start_matches("JSON.parse(").trim_start();
        }
        let value = Value::deserialize(&mut serde_json::Deserializer::from_str(payload)).ok()?;
        match value {
            Value::Object(_) => Some(value),
            Value::String(inner) => serde_json::from_str(&inner).ok(),
            _ => None,
        }
    })
}

pub fn extract_youtube_from_html(html: &str, url: &str) -> Option<SiteReadResult> {
    let url = parse_public_url(url)?;
    let id = video_id(&url)?;
    let player = embedded_json(html, "ytInitialPlayerResponse")?;
    if player
        .pointer("/playabilityStatus/status")
        .is_some_and(|status| status != "OK")
    {
        return None;
    }
    let details = &player["videoDetails"];
    if field(details, "videoId") != id {
        return None;
    }
    let title = field(details, "title");
    if title.trim().is_empty() {
        return None;
    }
    let author = field(details, "author");
    let published = at(
        &player,
        "/microformat/playerMicroformatRenderer/publishDate",
    );
    let description = field(details, "shortDescription");
    let views = field(details, "viewCount");
    let mut metadata = Vec::new();
    if !author.is_empty() {
        metadata.push(format!("Channel: {author}"));
    }
    if !published.is_empty() {
        metadata.push(format!("Published: {published}"));
    }
    if !views.is_empty() {
        metadata.push(format!("Views: {views}"));
    }
    if !description.is_empty() {
        metadata.push(description.to_owned());
    }
    let mut output = result("youtube", title, author, published, &metadata.join("\n\n"));

    if let Some(data) = embedded_json(html, "ytInitialData") {
        let mut pending = vec![&data];
        let mut chapters = Vec::new();
        let mut seen = BTreeSet::new();
        while let Some(value) = pending.pop() {
            if let Some(chapter) = value.get("chapterRenderer") {
                let milliseconds = chapter["timeRangeStartMillis"]
                    .as_u64()
                    .or_else(|| field(chapter, "timeRangeStartMillis").parse().ok());
                let title = run_text(&chapter["title"]);
                if let Some(milliseconds) = milliseconds.filter(|_| !title.is_empty()) {
                    let seconds = milliseconds / 1000;
                    if seen.insert(seconds) {
                        chapters.push((seconds, title));
                    }
                }
            }
            match value {
                Value::Object(values) => pending.extend(values.values().rev()),
                Value::Array(values) => pending.extend(values.iter().rev()),
                _ => {}
            }
        }
        chapters.sort_by_key(|(seconds, _)| *seconds);
        let lines = chapters
            .into_iter()
            .map(|(seconds, title)| format!("- {}:{:02} {title}", seconds / 60, seconds % 60))
            .collect::<Vec<_>>();
        add_section(&mut output, "Chapters", &lines.join("\n"));
    }

    let tracks = player
        .pointer("/captions/playerCaptionsTracklistRenderer/captionTracks")
        .map_or(&[][..], array);
    let mut languages = Vec::new();
    for track in tracks {
        let track_url = field(track, "baseUrl");
        if caption_url(track_url).is_some() {
            let name = run_text(&track["name"]);
            languages.push(if name.is_empty() {
                field(track, "languageCode").to_owned()
            } else {
                name
            });
            public_link(&mut output, track_url);
        }
    }
    add_section(&mut output, "Captions", &languages.join(", "));
    Some(with_origin(output, &url))
}

fn caption_url(raw_url: &str) -> Option<Url> {
    parse_public_url(raw_url).filter(|url| {
        url.scheme() == "https"
            && matches!(
                url.host_str(),
                Some("www.youtube.com" | "youtube.com" | "m.youtube.com")
            )
            && url.path() == "/api/timedtext"
    })
}

pub async fn fetch_youtube_caption(
    client: &Client,
    url: &str,
    timeout_ms: u64,
) -> ReadResult<String> {
    let url = caption_url(url).ok_or_else(|| {
        (
            FailKind::InvalidUrl,
            "Expected a YouTube caption URL".into(),
        )
    })?;
    let payload = tokio::time::timeout(Duration::from_millis(timeout_ms), body(get(client, url)))
        .await
        .map_err(|_| (FailKind::Timeout, "Caption request timed out".into()))??;
    let payload = payload.trim_start_matches('\u{feff}').trim();
    let transcript = if payload.starts_with('{') {
        let data: Value = serde_json::from_str(payload)
            .map_err(|_| no_content("YouTube caption JSON is invalid"))?;
        array(&data["events"])
            .iter()
            .map(|event| {
                array(&event["segs"])
                    .iter()
                    .map(|segment| field(segment, "utf8"))
                    .collect::<String>()
            })
            .filter(|line| !line.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    } else if payload.starts_with("WEBVTT") {
        payload
            .split("\n\n")
            .filter_map(|block| {
                let mut lines = block.lines();
                lines.find(|line| line.contains(" --> "))?;
                Some(lines.collect::<Vec<_>>().join("\n"))
            })
            .map(|line| clean_html(&line))
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        xml_text(payload, &["transcript", "timedtext"], &[], &["text", "p"])
            .map(|(_, text)| text)
            .unwrap_or_default()
    };
    if transcript.trim().is_empty() {
        return Err(no_content("YouTube captions are empty"));
    }
    Ok(transcript)
}

async fn stack_request(client: &Client, site: &str, path: &[&str]) -> ReadResult<Value> {
    let mut api = endpoint("https://api.stackexchange.com/2.3/", path);
    api.query_pairs_mut()
        .append_pair("site", site)
        .append_pair("filter", "withbody")
        .append_pair("pagesize", "50");
    let data = json(client, api).await?;
    if let Some(id) = data.get("error_id").and_then(Value::as_u64) {
        let kind = if matches!(id, 429 | 502) {
            FailKind::RateLimited
        } else {
            FailKind::NetworkError
        };
        return Err((kind, format!("Stack Exchange API error {id}")));
    }
    Ok(data)
}

async fn stackexchange(client: &Client, url: &Url) -> ReadResult {
    let path = parts(url);
    let site = stack_site(url.host_str().unwrap_or_default()).unwrap_or_default();
    let answer_id = matches!(path[0].as_str(), "a" | "answers").then_some(path[1].as_str());
    let question_id = if let Some(answer_id) = answer_id {
        let data = stack_request(client, site, &["answers", answer_id]).await?;
        data.pointer("/items/0/question_id")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                (
                    FailKind::NotFound,
                    "Stack Exchange answer was not found".into(),
                )
            })?
            .to_string()
    } else {
        path[1].to_owned()
    };
    let question_data = stack_request(client, site, &["questions", &question_id]).await?;
    let question = question_data.pointer("/items/0").ok_or_else(|| {
        (
            FailKind::NotFound,
            "Stack Exchange question was not found".into(),
        )
    })?;
    let body = clean_html(field(question, "body"));
    if body.is_empty() {
        return Err(no_content("Stack Exchange question has no body"));
    }
    let author = clean_html(at(question, "/owner/display_name"));
    let title = clean_html(field(question, "title"));
    let mut output = result(
        "stackexchange",
        &title,
        &author,
        &unix_time(question, "creation_date"),
        &body,
    );
    if question_data["backoff"].as_u64().is_some() {
        output.truncated_note =
            Some("Stack Exchange asked the client to pause API requests".into());
        return Ok(with_origin(output, url));
    }

    let mut ids = vec![question_id.clone()];
    let mut truncated = false;
    let mut backoff = false;
    match stack_request(client, site, &["questions", &question_id, "answers"]).await {
        Ok(answers) => {
            truncated |= answers["has_more"].as_bool() == Some(true);
            backoff = answers["backoff"].as_u64().is_some();
            for answer in array(&answers["items"]) {
                let author = clean_html(at(answer, "/owner/display_name"));
                let body = clean_html(field(answer, "body"));
                let heading = if answer["is_accepted"].as_bool() == Some(true) {
                    "Accepted answer"
                } else {
                    "Answer"
                };
                add_section(&mut output, &format!("{heading} by {author}"), &body);
                if let Some(id) = answer["answer_id"].as_u64() {
                    ids.push(id.to_string());
                }
            }
        }
        Err((FailKind::RateLimited | FailKind::Blocked | FailKind::LoginRequired, _)) => {
            truncated = true;
            backoff = true;
        }
        Err(_) => truncated = true,
    }
    if !backoff {
        match stack_request(client, site, &["posts", &ids.join(";"), "comments"]).await {
            Ok(comments) => {
                truncated |= comments["has_more"].as_bool() == Some(true);
                let comments = array(&comments["items"])
                    .iter()
                    .map(|comment| {
                        let author = clean_html(at(comment, "/owner/display_name"));
                        let text = clean_html(field(comment, "body"));
                        let label = if comment["post_id"]
                            .as_u64()
                            .is_some_and(|id| id.to_string() == question_id)
                        {
                            "Question".to_owned()
                        } else {
                            format!("Answer {}", comment["post_id"])
                        };
                        format!("- {label}, {author}: {text}")
                    })
                    .collect::<Vec<_>>();
                add_section(&mut output, "Comments", &comments.join("\n"));
            }
            Err(_) => truncated = true,
        }
    }
    if truncated || backoff {
        output.truncated_note = Some("Some Stack Exchange answers or comments were omitted".into());
    }
    Ok(with_origin(output, url))
}

async fn npm(client: &Client, url: &Url) -> ReadResult {
    let path = parts(url);
    let scoped = path[1].starts_with('@') && !path[1].contains('/');
    if scoped && path.len() < 3 {
        return Err((
            FailKind::InvalidUrl,
            "Scoped npm package name is incomplete".into(),
        ));
    }
    let name = if scoped {
        format!("{}/{}", path[1], path[2])
    } else {
        path[1].clone()
    };
    let package_end = if scoped { 3 } else { 2 };
    let registry = endpoint("https://registry.npmjs.org", &[&name]);
    let metadata = json(client, registry).await?;
    let version = if path.get(package_end).is_some_and(|part| part == "v") {
        path.get(package_end + 1).map(String::as_str).unwrap_or("")
    } else {
        at(&metadata, "/dist-tags/latest")
    };
    let release = metadata
        .get("versions")
        .and_then(|v| v.get(version))
        .ok_or_else(|| {
            (
                FailKind::NotFound,
                "npm package version was not found".into(),
            )
        })?;
    let description = field(release, "description");
    let description = if description.is_empty() {
        field(&metadata, "description")
    } else {
        description
    };
    let author = release
        .get("author")
        .and_then(|v| v.as_str().or_else(|| v["name"].as_str()))
        .unwrap_or("");
    let published = metadata.get("time").map_or("", |time| field(time, version));
    let summary = if description.is_empty() {
        format!("Version {version}")
    } else {
        format!("{description}\n\nVersion {version}")
    };
    let mut output = result("npm", &name, author, published, &summary);
    public_link(&mut output, field(release, "homepage"));
    let spec = format!("{name}@{version}");
    let segments = spec.split('/').chain(["README.md"]).collect::<Vec<_>>();
    let readme = body(get(client, endpoint("https://unpkg.com", &segments))).await;
    let readme = match readme {
        Ok(readme) if !readme.trim().is_empty() && !readme.trim_start().starts_with(['<', '{']) => {
            readme
        }
        _ if version == at(&metadata, "/dist-tags/latest") => {
            field(&metadata, "readme").trim().to_owned()
        }
        _ => String::new(),
    };
    if readme.is_empty() || readme == "ERROR: No README data found!" {
        output.truncated_note = Some("No package README was returned".into());
    } else {
        add_section(&mut output, "README", &readme);
    }
    Ok(with_origin(output, url))
}

async fn jma(client: &Client, url: &Url) -> ReadResult {
    if url.path().starts_with("/bosai/amedas") {
        return amedas(client, url).await;
    }

    let code = url
        .fragment()
        .and_then(|fragment| {
            url::form_urlencoded::parse(fragment.as_bytes())
                .find(|(key, value)| key == "area_code" && value.len() == 6 && digits(value))
                .map(|(_, value)| value.into_owned())
        })
        .or_else(|| {
            url.query_pairs()
                .find(|(key, value)| key == "area_code" && value.len() == 6 && digits(value))
                .map(|(_, value)| value.into_owned())
        })
        .or_else(|| {
            let file = url.path_segments()?.next_back()?;
            let code = file.strip_suffix(".json")?;
            (code.len() == 6 && digits(code)).then(|| code.to_owned())
        })
        .unwrap_or_else(|| "010000".into());
    let data = json(
        client,
        endpoint(
            "https://www.jma.go.jp/bosai/forecast/data/forecast/",
            &[&format!("{code}.json")],
        ),
    )
    .await?;
    weather_forecast(&data, url)
}

fn weather_forecast(data: &Value, url: &Url) -> ReadResult {
    let first = data
        .get(0)
        .ok_or_else(|| no_content("JMA forecast is empty"))?;
    let nationwide = first.get("srf").is_some();
    let report = first.get("srf").unwrap_or(first);
    let reports: Box<dyn Iterator<Item = &Value>> = if nationwide {
        Box::new(array(data).iter().filter_map(|office| office.get("srf")))
    } else {
        Box::new(array(data).iter())
    };
    let mut periods = Vec::new();
    for report in reports {
        for series in array(&report["timeSeries"]) {
            let areas = &series["areas"];
            let areas = if areas.is_object() {
                std::slice::from_ref(areas)
            } else {
                array(areas)
            };
            for area in areas {
                let name = at(area, "/area/name");
                for (index, weather) in array(&area["weathers"]).iter().enumerate() {
                    let time = series["timeDefines"]
                        .get(index)
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let weather = weather.as_str().unwrap_or("").trim();
                    if !weather.is_empty() {
                        periods.push(format!("- {time} {name} — {weather}"));
                    }
                }
            }
        }
    }
    if periods.is_empty() {
        return Err(no_content("JMA forecast contains no weather periods"));
    }
    let title = if nationwide {
        "気象庁 全国の天気予報"
    } else {
        "気象庁 天気予報"
    };
    let author = if nationwide {
        "気象庁"
    } else {
        field(report, "publishingOffice")
    };
    let output = result(
        "jma",
        title,
        author,
        field(report, "reportDatetime"),
        &periods.join("\n"),
    );
    Ok(with_origin(output, url))
}

async fn amedas(client: &Client, url: &Url) -> ReadResult {
    let base = "https://www.jma.go.jp/bosai/amedas/data/";
    let latest = body(get(client, endpoint(base, &["latest_time.txt"]))).await?;
    let published = DateTime::parse_from_rfc3339(latest.trim_start_matches('\u{feff}').trim())
        .map_err(|_| no_content("JMA observation time is invalid"))?;
    let stamp = published.format("%Y%m%d%H%M%S").to_string();
    let map = json(client, endpoint(base, &["map", &format!("{stamp}.json")])).await?;
    let stations = json(
        client,
        endpoint(
            "https://www.jma.go.jp/bosai/amedas/const/",
            &["amedastable.json"],
        ),
    )
    .await;
    let entries = map
        .as_object()
        .ok_or_else(|| no_content("JMA station observations are missing"))?;
    let station_filter = url.fragment().and_then(|fragment| {
        url::form_urlencoded::parse(fragment.as_bytes())
            .find(|(key, value)| key == "amdno" && value.len() == 5 && digits(value))
            .map(|(_, value)| value.into_owned())
    });
    let mut observations = Vec::new();
    let mut truncated = false;
    for (id, weather) in entries {
        if station_filter.as_ref().is_some_and(|station| station != id) {
            continue;
        }
        let values = [
            ("気温", "temp", "℃"),
            ("降水", "precipitation1h", " mm/h"),
            ("風速", "wind", " m/s"),
            ("湿度", "humidity", "%"),
        ]
        .into_iter()
        .filter_map(|(label, key, unit)| {
            let value = weather[key].get(0)?.as_f64()?;
            let quality = weather[key].get(1)?.as_u64()?;
            (quality == 0).then(|| format!("{label} {value}{unit}"))
        })
        .collect::<Vec<_>>();
        if values.is_empty() {
            continue;
        }
        if observations.len() >= 100 {
            truncated = true;
            break;
        }
        let station = stations
            .as_ref()
            .ok()
            .and_then(|all| all.get(id))
            .and_then(|city| city["kjName"].as_str())
            .unwrap_or(id);
        observations.push(format!("- {station}: {}", values.join(" / ")));
    }
    let mut output = result(
        "jma",
        "気象庁 アメダス",
        "気象庁",
        &published.to_rfc3339(),
        &observations.join("\n"),
    );
    if truncated {
        output.truncated_note =
            Some("Only the first 100 JMA stations with readings are included".into());
    }
    Ok(with_origin(output, url))
}

async fn nhk(client: &Client, url: &Url) -> ReadResult {
    if url.path() == "/" {
        return nhk_home(client, url).await;
    }
    let html = body(get(client, url.clone())).await?;
    static JSON_LD: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?is)<script\b[^>]*\btype\s*=\s*['"]application/ld\+json['"][^>]*>(.*?)</script\s*>"#).unwrap()
    });
    for capture in JSON_LD.captures_iter(&html) {
        let Ok(data) = serde_json::from_str::<Value>(capture[1].trim()) else {
            continue;
        };
        let mut pending = vec![&data];
        while let Some(item) = pending.pop() {
            let article_type = item.get("@type").and_then(Value::as_str).unwrap_or("");
            if matches!(
                article_type,
                "NewsArticle" | "Article" | "ReportageNewsArticle"
            ) {
                let headline = clean_html(field(item, "headline"));
                let article = clean_html(field(item, "articleBody"));
                let description = clean_html(field(item, "description"));
                let author = ["author", "publisher"]
                    .iter()
                    .find_map(|key| {
                        let value = &item[*key];
                        value
                            .as_str()
                            .or_else(|| value["name"].as_str())
                            .or_else(|| value.pointer("/0/name")?.as_str())
                    })
                    .unwrap_or("NHK");
                let mut result = result(
                    "nhk",
                    &headline,
                    author,
                    field(item, "datePublished"),
                    if article.is_empty() {
                        &description
                    } else {
                        &article
                    },
                );
                if article.is_empty() {
                    result.truncated_note =
                        Some("NHK published only a summary in structured data".into());
                }
                return Ok(with_origin(result, url));
            }
            pending.extend(array(&item["@graph"]));
            pending.extend(array(item));
        }
    }
    Err(no_content(
        "NHK page did not publish structured article data",
    ))
}

async fn nhk_home(client: &Client, url: &Url) -> ReadResult {
    let notices_url =
        Url::parse("https://www.nhk.or.jp/assets/settings/noltopv2.json").expect("fixed URL");
    let news_url =
        Url::parse("https://api.nhk.jp/r8/l/newsarticle/pl/news-nwa-main-nationwide.json?size=7")
            .expect("fixed URL");
    let (notices, news) = tokio::join!(json(client, notices_url), json(client, news_url));
    let mut output = result("nhk", "NHK", "NHK", "", "");
    if let Ok(notices) = &notices {
        let entries = ["topv2_important_info", "topv2_info", "topv2_left_special"]
            .into_iter()
            .flat_map(|key| array(&notices[key]["contents"]));
        let mut lines = Vec::new();
        for entry in entries {
            let text = ["title", "heading", "text"]
                .into_iter()
                .map(|key| field(entry, key))
                .find(|text| !text.is_empty())
                .unwrap_or("");
            let text = clean_html(text);
            if !text.is_empty() {
                lines.push(format!("- {text}"));
                public_link(&mut output, field(entry, "url"));
            }
        }
        add_section(&mut output, "お知らせ", &lines.join("\n"));
    }
    if let Ok(news) = &news {
        let mut stories = Vec::new();
        for article in array(&news["result"]) {
            let title = clean_html(field(article, "name"));
            if title.is_empty() {
                continue;
            }
            let description = clean_html(field(article, "abstract"));
            stories.push(format!("- {title}\n  {description}"));
            public_link(&mut output, field(article, "canonical"));
        }
        add_section(&mut output, "ニュース", &stories.join("\n"));
    }
    if output.text.is_empty() {
        return Err(news
            .err()
            .or_else(|| notices.err())
            .unwrap_or_else(|| no_content("NHK returned no news or notices")));
    }
    if notices.is_err() || news.is_err() {
        output.truncated_note =
            Some("One of NHK’s public feeds did not respond successfully".into());
    }
    Ok(with_origin(output, url))
}

fn law_id(url: &Url) -> Option<String> {
    let path = parts(url);
    let parts: Vec<_> = path.iter().map(String::as_str).collect();
    let mut id = match parts.as_slice() {
        ["law", id] | ["api", "2", "law_data", id] => (*id).to_owned(),
        ["law", id, revision] if revision.starts_with(id) => (*revision).to_owned(),
        ["law", id, revision] => format!("{id}_{revision}"),
        ["document"] => url
            .query_pairs()
            .find(|(key, _)| key == "lawid")?
            .1
            .into_owned(),
        _ => return None,
    };
    if let Some(combined) = url
        .query_pairs()
        .find(|(key, value)| key == "law_revision_id" && value.starts_with(id.as_str()))
    {
        id = combined.1.into_owned();
    }
    let base = id.split('_').next()?;
    (base.len() == 15 && base.bytes().all(|byte| byte.is_ascii_alphanumeric()) && token(&id))
        .then_some(id)
}

async fn egov(client: &Client, url: &Url) -> ReadResult {
    let id =
        law_id(url).ok_or_else(|| (FailKind::InvalidUrl, "Law identifier is missing".into()))?;
    let mut api = endpoint("https://laws.e-gov.go.jp/api/2/", &["law_data", &id]);
    api.query_pairs_mut().append_pair("response_format", "xml");
    let xml = body(get(client, api).header(reqwest::header::ACCEPT, "application/xml")).await?;
    let (title, text) = xml_text(
        &xml,
        &["Law"],
        &["LawTitle"],
        &[
            "ArticleCaption",
            "ArticleTitle",
            "ParagraphNum",
            "ItemTitle",
            "Sentence",
            "ChapterTitle",
            "SectionTitle",
            "PartTitle",
            "SupplProvisionLabel",
            "TableColumn",
        ],
    )
    .ok_or_else(|| no_content("e-Gov did not return a law document"))?;
    Ok(with_origin(result("egov", &title, "e-Gov", "", &text), url))
}

fn xml_text(
    xml: &str,
    required: &[&str],
    titles: &[&str],
    blocks: &[&str],
) -> Option<(String, String)> {
    let mut reader = Reader::from_str(xml);
    let mut depth = 0usize;
    let mut seen_root = false;
    let mut capture = None;
    let mut buffer = String::new();
    let mut title = String::new();
    let mut text = Vec::new();
    loop {
        match reader.read_event().ok()? {
            Event::Start(tag) => {
                depth += 1;
                let name = tag.local_name();
                let name = name.as_ref();
                seen_root |= required.contains(&name);
                if capture.is_none() && (titles.contains(&name) || blocks.contains(&name)) {
                    capture = Some((depth, titles.contains(&name)));
                    buffer.clear();
                }
            }
            Event::Text(value) if capture.is_some() => buffer.push_str(&value),
            Event::CData(value) if capture.is_some() => buffer.push_str(&value),
            Event::GeneralRef(value) if capture.is_some() => {
                if let Some(character) = value.resolve_char_ref().ok()? {
                    buffer.push(character);
                } else {
                    let entity = format!("&{};", &*value);
                    buffer.push_str(&quick_xml::escape::unescape(&entity).ok()?);
                }
            }
            Event::End(_) => {
                if let Some((start, is_title)) = capture.filter(|(start, _)| *start == depth) {
                    debug_assert_eq!(start, depth);
                    let value = buffer.trim();
                    if !value.is_empty() {
                        if is_title {
                            title = value.into();
                        } else {
                            text.push(value.to_owned());
                        }
                    }
                    capture = None;
                }
                depth = depth.checked_sub(1)?;
            }
            Event::DocType(_) => return None,
            Event::Eof => break,
            _ => {}
        }
    }
    (seen_root && depth == 0 && !text.is_empty()).then(|| (title, text.join("\n")))
}

async fn github(client: &Client, url: &Url) -> ReadResult {
    let path = parts(url);
    let base = "https://api.github.com/repos/";
    let [owner, repo, ..] = path.as_slice() else {
        return Err(no_content("GitHub repository is missing"));
    };
    let repo_label = format!("{owner}/{repo}");
    let raw =
        |api| get(client, api).header(reqwest::header::ACCEPT, "application/vnd.github.raw+json");
    let mut output = match path.get(2).map(String::as_str) {
        None => {
            let api = endpoint(base, &[owner, repo, "readme"]);
            let markdown = body(raw(api)).await?;
            result("github", &repo_label, owner, "", &markdown)
        }
        Some("blob") => {
            let mut content = None;
            let mut last_error = None;
            for boundary in 4..path.len().min(12) {
                let git_ref = path[3..boundary].join("/");
                let mut segments = vec![owner.as_str(), repo.as_str(), "contents"];
                segments.extend(path[boundary..].iter().map(String::as_str));
                let mut api = endpoint(base, &segments);
                api.query_pairs_mut().append_pair("ref", &git_ref);
                match body(raw(api)).await {
                    Ok(text) => {
                        content = Some(text);
                        break;
                    }
                    Err(error) if error.0 == FailKind::NotFound => last_error = Some(error),
                    Err(error) => return Err(error),
                }
            }
            let content = content.ok_or_else(|| {
                last_error.unwrap_or_else(|| no_content("GitHub file is missing"))
            })?;
            result(
                "github",
                &format!("{repo_label}/{}", path.last().unwrap_or(repo)),
                owner,
                "",
                &content,
            )
        }
        Some("issues" | "pull") => {
            let pull = path[2] == "pull";
            let id = &path[3];
            let route = if pull { "pulls" } else { "issues" };
            let item = json(client, endpoint(base, &[owner, repo, route, id])).await?;
            let title = field(&item, "title");
            if title.trim().is_empty() {
                return Err(no_content("GitHub issue or pull request is missing"));
            }
            let mut output = result(
                "github",
                title,
                at(&item, "/user/login"),
                field(&item, "created_at"),
                field(&item, "body"),
            );
            let heading = if pull {
                format!("Pull request #{id}")
            } else {
                format!("Issue #{id}")
            };
            add_section(
                &mut output,
                "Status",
                &format!("{heading} · {}", field(&item, "state")),
            );
            let mut truncated = false;
            for route in if pull {
                &["issues", "pulls"][..]
            } else {
                &["issues"][..]
            } {
                let mut api = endpoint(base, &[owner, repo, route, id, "comments"]);
                api.query_pairs_mut().append_pair("per_page", "50");
                match json(client, api).await {
                    Ok(comments) => {
                        let comments = array(&comments);
                        truncated |= comments.len() == 50;
                        let rendered = comments
                            .iter()
                            .filter_map(|item| {
                                public_link(&mut output, field(item, "html_url"));
                                let body = field(item, "body").trim();
                                (!body.is_empty()).then(|| {
                                    format!(
                                        "- @{}: {}",
                                        at(item, "/user/login"),
                                        body.replace('\n', "\n  ")
                                    )
                                })
                            })
                            .collect::<Vec<_>>();
                        add_section(
                            &mut output,
                            if *route == "issues" {
                                "Comments"
                            } else {
                                "Review comments"
                            },
                            &rendered.join("\n"),
                        );
                    }
                    Err((
                        FailKind::Blocked | FailKind::RateLimited | FailKind::LoginRequired,
                        _,
                    )) => {
                        truncated = true;
                        break;
                    }
                    Err(_) => truncated = true,
                }
            }
            if truncated {
                output.truncated_note = Some("Some GitHub comments were omitted".into());
            }
            output
        }
        _ => return Err((FailKind::UnsupportedType, "Unsupported GitHub page".into())),
    };
    output = with_origin(output, url);
    Ok(output)
}

async fn hacker_news(client: &Client, url: &Url) -> ReadResult {
    let id = url
        .query_pairs()
        .find(|(key, _)| key == "id")
        .map(|(_, id)| id.into_owned())
        .ok_or_else(|| {
            (
                FailKind::InvalidUrl,
                "Hacker News item ID is missing".into(),
            )
        })?;
    let item = json(
        client,
        endpoint("https://hn.algolia.com/api/v1/items/", &[&id]),
    )
    .await?;
    let title = field(&item, "title");
    let title = if title.is_empty() {
        format!("Hacker News item {id}")
    } else {
        title.into()
    };
    let text = clean_html(field(&item, "text"));
    let mut output = result(
        "hacker_news",
        &title,
        field(&item, "author"),
        field(&item, "created_at"),
        &text,
    );
    let link = field(&item, "url");
    if text.is_empty() && !link.is_empty() {
        add_section(&mut output, "Story", &format!("{title}\n\n{link}"));
    }
    public_link(&mut output, link);
    let (comments, truncated) = reply_lines(
        array(&item["children"]),
        |item| array(&item["children"]),
        |item| {
            let content = clean_html(field(item, "text"));
            (!content.is_empty()).then(|| format!("{}: {content}", field(item, "author")))
        },
    );
    add_section(&mut output, "Discussion", &comments);
    if truncated {
        output.truncated_note = Some("Some Hacker News comments were omitted".into());
    }
    Ok(with_origin(output, url))
}

async fn wikipedia(client: &Client, url: &Url) -> ReadResult {
    let host = wikipedia_host(url.host_str().unwrap_or_default())
        .ok_or_else(|| (FailKind::InvalidUrl, "Wikipedia language is missing".into()))?;
    let base = format!("https://{host}/api/rest_v1/page/");
    let path = parts(url);
    let article = path[1..].join("/");
    let summary = json(client, endpoint(&base, &["summary", &article])).await;
    match summary {
        Ok(data) if !field(&data, "extract").trim().is_empty() => {
            let mut output = result(
                "wikipedia",
                field(&data, "title"),
                "Wikipedia",
                field(&data, "timestamp"),
                field(&data, "extract"),
            );
            output.truncated_note = Some("Wikipedia article summary".into());
            public_link(&mut output, at(&data, "/content_urls/desktop/page"));
            return Ok(with_origin(output, url));
        }
        Err(error)
            if matches!(
                error.0,
                FailKind::LoginRequired | FailKind::Blocked | FailKind::RateLimited
            ) =>
        {
            return Err(error);
        }
        _ => {}
    }
    let data = json(client, endpoint(&base, &["mobile-sections", &article])).await?;
    let sections = ["/lead/sections", "/remaining/sections"]
        .into_iter()
        .flat_map(|p| data.pointer(p).map_or(&[][..], array));
    let mut output = result(
        "wikipedia",
        at(&data, "/lead/displaytitle"),
        "Wikipedia",
        at(&data, "/lead/lastmodified"),
        "",
    );
    output.title = clean_html(&output.title);
    output.markdown = format!("# {}", output.title);
    for section in sections {
        let title = clean_html(field(section, "line"));
        let text = clean_html(field(section, "text"));
        add_section(
            &mut output,
            if title.is_empty() { "Overview" } else { &title },
            &text,
        );
    }
    Ok(with_origin(output, url))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_known_forms_without_matching_lookalike_hosts() {
        for (url, source) in [
            ("https://x.com/name/status/123", "x"),
            (
                "https://www.reddit.com/r/rust/comments/abc123/title/",
                "reddit",
            ),
            ("https://bsky.app/profile/did:plc:abc/post/key", "bluesky"),
            ("https://youtu.be/dQw4w9WgXcQ", "youtube"),
            (
                "https://math.stackexchange.com/questions/42/title",
                "stackexchange",
            ),
            ("https://www.npmjs.com/package/@scope/pkg/v/1.0.0", "npm"),
            (
                "https://www.jma.go.jp/bosai/forecast/#area_code=130000",
                "jma",
            ),
            ("https://www3.nhk.or.jp/news/html/20261228/k100.html", "nhk"),
            ("https://laws.e-gov.go.jp/law/129AC0000000089", "egov"),
            ("https://github.com/a/b/pull/12", "github"),
            ("https://news.ycombinator.com/item?id=1", "hacker_news"),
            ("https://ja.m.wikipedia.org/wiki/記事", "wikipedia"),
        ] {
            assert_eq!(route_site(url), SiteRoute::Reader(source), "{url}");
        }
        assert_eq!(
            route_site("https://evilx.com/a/status/123"),
            SiteRoute::None
        );
        assert_eq!(
            route_site("https://x.com.evil.test/a/status/123"),
            SiteRoute::None
        );
        assert_eq!(route_site("https://person@github.com/a/b"), SiteRoute::None);
        assert_eq!(
            route_site("https://github.com/a/b/security"),
            SiteRoute::None
        );
    }

    #[test]
    fn routes_intrinsically_unsupported_or_blocked_pages() {
        assert!(matches!(
            route_site("https://x.com/i/lists/123"),
            SiteRoute::DirectRefuse {
                kind: FailKind::UnsupportedType,
                ..
            }
        ));
        assert!(matches!(
            route_site("https://x.com/i/article/123"),
            SiteRoute::DirectRefuse {
                kind: FailKind::Blocked,
                ..
            }
        ));
        assert!(matches!(
            route_site("https://www.reddit.com/r/rust/search?q=async"),
            SiteRoute::DirectRefuse {
                kind: FailKind::UnsupportedType,
                ..
            }
        ));
    }

    #[test]
    fn recognizes_login_redirects_and_success_status_challenges() {
        let login = Url::parse("https://old.reddit.com/login/?reason=lor2").unwrap();
        assert_eq!(
            wall_error(&login, 404, &[], "").unwrap().0,
            FailKind::LoginRequired
        );
        let endpoint = Url::parse("https://old.reddit.com/r/rust.json").unwrap();
        assert_eq!(
            wall_error(
                &endpoint,
                202,
                &[("cf-mitigated".into(), "challenge".into())],
                ""
            )
            .unwrap()
            .0,
            FailKind::Blocked
        );
        assert!(wall_error(&endpoint, 200, &[("cf-ray".into(), "ordinary".into())], "").is_none());
    }

    #[test]
    fn youtube_extracts_verified_metadata_chapters_and_caption_urls() {
        let html = r#"<script>var ytInitialPlayerResponse = {
            "playabilityStatus":{"status":"OK"},
            "videoDetails":{"videoId":"dQw4w9WgXcQ","title":"A {quoted} title","author":"Channel","viewCount":"123","shortDescription":"Details"},
            "microformat":{"playerMicroformatRenderer":{"publishDate":"2025-06-01"}},
            "captions":{"playerCaptionsTracklistRenderer":{"captionTracks":[
                {"baseUrl":"https://www.youtube.com/api/timedtext?v=dQw4w9WgXcQ","languageCode":"en"},
                {"baseUrl":"https://localhost/api/timedtext","languageCode":"bad"}
            ]}}
        }; window["ytInitialData"] = {"contents":[{"chapterRenderer":{"title":{"simpleText":"Intro"},"timeRangeStartMillis":9000}}]};</script>"#;
        let result = extract_youtube_from_html(html, "https://youtu.be/dQw4w9WgXcQ").unwrap();
        assert_eq!(result.title, "A {quoted} title");
        assert_eq!(result.author, "Channel");
        assert_eq!(result.published, "2025-06-01");
        assert!(result.markdown.contains("0:09 Intro"));
        assert!(result.markdown.contains("Views: 123"));
        assert_eq!(result.links.len(), 2);
        assert!(extract_youtube_from_html(html, "https://youtu.be/XXXXXXXXXXX").is_none());
        assert!(
            extract_youtube_from_html(
                &html.replace("\"OK\"", "\"LOGIN_REQUIRED\""),
                "https://youtu.be/dQw4w9WgXcQ"
            )
            .is_none()
        );
    }

    #[test]
    fn renders_nested_reddit_comments_and_caps_comment_count() {
        let value = serde_json::json!([{"kind":"t1","data":{"author":"first","body":"first text","replies":{"data":{"children":[
            {"kind":"t1","data":{"author":"next","body":"nested text"}}
        ]}}}}]);
        let (comments, truncated) = reply_lines(array(&value), reddit_children, reddit_comment);
        assert_eq!(comments, "- u/first: first text\n  - u/next: nested text");
        assert!(!truncated);
        let repeated = vec![value[0].clone(); MAX_COMMENTS + 1];
        assert!(reply_lines(&repeated, reddit_children, reddit_comment).1);
    }

    #[test]
    fn renders_nationwide_and_local_jma_forecasts() {
        let url = Url::parse("https://www.jma.go.jp/bosai/forecast/").unwrap();
        let first_area = serde_json::json!({"area":{"name":"東京"},"weathers":["晴れ"]});
        let second_area = serde_json::json!({"area":{"name":"大阪"},"weathers":["曇り"]});
        let report = |areas| {
            serde_json::json!({"publishingOffice":"気象庁", "timeSeries":[{
                "timeDefines":["2026-12-28T09:00:00+09:00"], "areas":areas
            }]})
        };
        let local = serde_json::json!([report(serde_json::json!([first_area.clone()]))]);
        let nationwide = serde_json::json!([
            {"srf":report(first_area)},
            {"srf":report(second_area)}
        ]);
        let local = weather_forecast(&local, &url).unwrap();
        assert!(local.text.contains("東京 — 晴れ"));
        assert!(!local.text.contains("大阪"));
        let nationwide = weather_forecast(&nationwide, &url).unwrap();
        assert_eq!(nationwide.title, "気象庁 全国の天気予報");
        assert!(nationwide.text.contains("東京 — 晴れ"));
        assert!(nationwide.text.contains("大阪 — 曇り"));
        assert!(matches!(
            weather_forecast(&serde_json::json!([{ "srf": {} }]), &url),
            Err((FailKind::Empty, _))
        ));
    }

    #[test]
    fn renders_law_xml_without_accepting_error_documents_or_dtds() {
        let xml = "<Root><Law><LawTitle>題名</LawTitle><Sentence>第一条 &amp; 第二条</Sentence></Law></Root>";
        assert_eq!(
            xml_text(xml, &["Law"], &["LawTitle"], &["Sentence"]),
            Some(("題名".into(), "第一条 & 第二条".into()))
        );
        assert!(
            xml_text(
                "<Error><Sentence>Failed</Sentence></Error>",
                &["Law"],
                &[],
                &["Sentence"]
            )
            .is_none()
        );
        assert!(
            xml_text(
                "<!DOCTYPE Law><Law><Sentence>Invalid</Sentence></Law>",
                &["Law"],
                &[],
                &["Sentence"]
            )
            .is_none()
        );
    }

    #[test]
    fn encodes_api_segments_and_restricts_caption_destinations() {
        assert_eq!(
            endpoint("https://registry.npmjs.org", &["@scope/pkg"]).as_str(),
            "https://registry.npmjs.org/@scope%2Fpkg"
        );
        assert_eq!(
            parts(&Url::parse("https://en.wikipedia.org/wiki/Rust_%26_C%2B%2B").unwrap())[1],
            "Rust_&_C++"
        );
        assert!(caption_url("https://www.youtube.com/api/timedtext?v=abc").is_some());
        assert!(caption_url("https://www.youtube.com/redirect?q=http://127.0.0.1").is_none());
        assert!(caption_url("https://www.youtube.com.evil.test/api/timedtext").is_none());
    }

    #[test]
    fn routes_x_profiles_and_still_refuses_private_views() {
        for url in [
            "https://x.com/rustlang",
            "https://twitter.com/rustlang/",
            "https://x.com/i/web/status/12345",
            "https://x.com/rustlang/status/12345",
        ] {
            assert_eq!(route_site(url), SiteRoute::Reader("x"), "{url}");
        }
        assert_eq!(route_site("https://x.com/home"), SiteRoute::None);
        assert_eq!(route_site("https://x.com/i"), SiteRoute::None);
        for url in ["https://x.com/search?q=rust", "https://x.com/i/lists/7"] {
            assert!(matches!(
                route_site(url),
                SiteRoute::DirectRefuse {
                    kind: FailKind::UnsupportedType,
                    ..
                }
            ));
        }
        assert!(matches!(
            route_site("https://x.com/i/article/7"),
            SiteRoute::DirectRefuse {
                kind: FailKind::Blocked,
                ..
            }
        ));
    }

    #[test]
    fn parses_fxtwitter_and_vxtwitter_tweets() {
        let tweet = serde_json::json!({
            "id": "1234567890",
            "text": "Rust 2026 ships today",
            "created_at": "Sun Dec 28 08:00:00 +0000 2025",
            "created_timestamp": 1766908800,
            "replies": 12,
            "retweets": 34,
            "likes": 56,
            "views": 789,
            "replying_to": "someone",
            "author": {"name": "Rust Language", "screen_name": "rustlang"},
            "media": {"all": [
                {"type": "photo", "url": "https://pbs.twimg.com/media/a.jpg", "altText": "Logo"},
                {"type": "video", "url": "https://pbs.twimg.com/media/b.mp4", "altText": ""}
            ]},
            "quote": {
                "text": "Quoted body",
                "created_at": "Sat Dec 27 08:00:00 +0000 2025",
                "author": {"name": "Quoted", "screen_name": "quoted"}
            }
        });
        let fixup = serde_json::json!({"code": 200, "message": "OK", "tweet": tweet});
        let vx = serde_json::json!({"tweet": tweet, "user_name": "Rust Language"});
        let fx = fixup
            .get("tweet")
            .filter(|value| value.is_object())
            .unwrap();
        let vx = vx.get("tweet").filter(|value| value.is_object()).unwrap();
        assert_eq!(x_tweet_result(fx).markdown, x_tweet_result(vx).markdown);

        let output = x_tweet_result(fx);
        assert_eq!(output.title, "Rust Language (@rustlang)");
        assert_eq!(output.author, "Rust Language (@rustlang)");
        assert!(!output.published.is_empty());
        assert!(output.markdown.starts_with("# Rust Language (@rustlang)"));
        assert!(
            output
                .markdown
                .contains("Metrics: 12 replies · 34 reposts · 56 likes · 789 views")
        );
        assert!(output.markdown.contains("Rust 2026 ships today"));
        assert!(output.markdown.contains("## Quoted post"));
        assert!(output.markdown.contains("> Quoted (@quoted)"));
        assert!(output.markdown.contains("> Quoted body"));
        assert!(output.markdown.contains("## Media"));
        assert!(
            output
                .markdown
                .contains("![Logo](https://pbs.twimg.com/media/a.jpg)")
        );
        assert!(
            output
                .markdown
                .contains("[video](https://pbs.twimg.com/media/b.mp4)")
        );
        assert!(
            output
                .links
                .contains(&"https://pbs.twimg.com/media/a.jpg".to_owned())
        );
        assert!(output.links.contains(&"https://x.com/rustlang".to_owned()));
        assert_eq!(
            output.truncated_note.as_deref(),
            Some("Earlier posts in the thread are omitted.")
        );
        let ellipsis =
            serde_json::json!({"text": "Thread continues…", "author": {"screen_name": "a"}});
        assert_eq!(
            x_tweet_result(&ellipsis).truncated_note.as_deref(),
            Some("The post body appears truncated.")
        );
        let empty = serde_json::json!({"text": "Done", "author": {"screen_name": "a"}});
        assert!(x_tweet_result(&empty).truncated_note.is_none());
    }

    #[test]
    fn parses_x_profiles_from_mirror_payload() {
        let profile = serde_json::json!({
            "screen_name": "rustlang",
            "name": "Rust Language",
            "description": "The Rust programming language",
            "followers": 100,
            "following": 5,
            "tweets": 42,
            "location": "Internet",
            "joined": "Tue Feb 19 04:44:25 +0000 2019",
            "website": "https://www.rust-lang.org"
        });
        let output = x_profile_result(&profile);
        assert_eq!(output.title, "Rust Language");
        assert!(output.markdown.starts_with("# Rust Language"));
        assert!(output.text.contains("@rustlang"));
        assert!(output.text.contains("The Rust programming language"));
        assert!(
            output
                .text
                .contains("Stats: 100 followers · 5 following · 42 posts")
        );
        assert!(output.text.contains("Location: Internet"));
        assert!(output.text.contains("Website: https://www.rust-lang.org"));
        assert!(
            output
                .links
                .contains(&"https://www.rust-lang.org".to_owned())
        );
    }

    #[test]
    fn maps_reddit_pages_onto_old_reddit_json() {
        for (page, api) in [
            (
                "https://www.reddit.com/r/rust/comments/abc123/title/",
                "https://old.reddit.com/r/rust/comments/abc123/title.json?limit=100&raw_json=1",
            ),
            (
                "https://old.reddit.com/r/rust/",
                "https://old.reddit.com/r/rust.json?limit=100&raw_json=1",
            ),
            (
                "https://www.reddit.com/user/ferris",
                "https://old.reddit.com/user/ferris.json?limit=100&raw_json=1",
            ),
            (
                "https://www.reddit.com/r/rust/wiki/faq",
                "https://old.reddit.com/r/rust/wiki/faq.json?limit=100&raw_json=1",
            ),
            (
                "https://redd.it/abc123",
                "https://old.reddit.com/comments/abc123.json?limit=100&raw_json=1",
            ),
        ] {
            let url = Url::parse(page).unwrap();
            assert_eq!(reddit_api(&url).as_str(), api, "{page}");
        }
    }

    #[test]
    fn parses_old_reddit_post_and_comment_tree() {
        let url = Url::parse("https://old.reddit.com/r/rust/comments/abc123/title/").unwrap();
        let payload = serde_json::json!([
            {"kind": "Listing", "data": {"children": [{"kind": "t3", "data": {
                "title": "Async channels",
                "author": "ferris",
                "subreddit": "rust",
                "score": 321,
                "num_comments": 3,
                "created_utc": 1766908800,
                "selftext": "Body text here",
                "url": "https://www.reddit.com/r/rust/comments/abc123/title/",
                "permalink": "/r/rust/comments/abc123/title/"
            }}]}},
            {"kind": "Listing", "data": {"children": [
                {"kind": "t1", "data": {"author": "alice", "body": "top comment", "replies": {"data": {"children": [
                    {"kind": "t1", "data": {"author": "bob", "body": "nested reply"}}
                ]}}}},
                {"kind": "more", "data": {"count": 7, "children": ["x", "y"]}}
            ]}}
        ]);
        let output = reddit_page(&payload, &url).unwrap();
        assert!(output.markdown.starts_with("# Async channels"));
        assert!(output.text.contains("Body text here"));
        assert!(
            output
                .markdown
                .contains("r/rust · u/ferris · 321 points · 3 comments")
        );
        assert!(output.markdown.contains("## Comments"));
        assert!(output.markdown.contains("- u/alice: top comment"));
        assert!(output.markdown.contains("\n  - u/bob: nested reply"));
        assert_eq!(
            output.truncated_note.as_deref(),
            Some("Showing 2 comments (7 additional replies omitted).")
        );
        assert_eq!(route_site(url.as_str()), SiteRoute::Reader("reddit"));

        let truncated = serde_json::json!([
            {"kind": "Listing", "data": {"children": [{"kind": "t3", "data": {"title": "T"}}]}},
            {"kind": "Listing", "data": {"children": [
                {"kind": "t1", "data": {"author": "a", "body": "first"}},
                {"kind": "more", "data": {"children": ["c1", "c2", "c3"]}}
            ]}}
        ]);
        assert_eq!(
            reddit_page(&truncated, &url)
                .unwrap()
                .truncated_note
                .as_deref(),
            Some("Showing 1 comments (3 additional replies omitted).")
        );
        assert!(matches!(
            reddit_page(
                &serde_json::json!([{"kind": "Listing", "data": {"children": []}}]),
                &url
            ),
            Err((FailKind::Empty, _))
        ));
    }

    #[test]
    fn parses_reddit_subreddit_and_wiki_payloads() {
        let url = Url::parse("https://old.reddit.com/r/rust").unwrap();
        let listing = serde_json::json!({"kind": "Listing", "data": {
            "after": "t3_next",
            "children": [
                {"kind": "t3", "data": {"title": "First post", "score": 9, "num_comments": 2,
                    "permalink": "/r/rust/comments/aaa/first/"}},
                {"kind": "t3", "data": {"title": "Second post"}}
            ]
        }});
        let output = reddit_page(&listing, &url).unwrap();
        assert_eq!(output.title, "r/rust");
        assert!(
            output
                .markdown
                .contains("- First post\n  9 points · 2 comments")
        );
        assert!(
            output
                .links
                .contains(&"https://www.reddit.com/r/rust/comments/aaa/first/".to_owned())
        );
        assert_eq!(
            output.truncated_note.as_deref(),
            Some("Only the first page of Reddit entries is included")
        );

        let wiki_url = Url::parse("https://old.reddit.com/r/rust/wiki/faq").unwrap();
        let wiki = serde_json::json!({"kind": "wikipage", "data": {"title": "Rust FAQ", "content_md": "Wiki body"}});
        let output = reddit_page(&wiki, &wiki_url).unwrap();
        assert_eq!(output.title, "Rust FAQ");
        assert!(output.text.contains("Wiki body"));
    }

    #[test]
    fn public_route_check_refuses_private_and_local_hosts() {
        for url in [
            "http://localhost/x",
            "http://api.localhost/x",
            "http://127.0.0.1/x",
            "http://[::1]/x",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.5/x",
            "http://192.168.1.1/x",
        ] {
            assert!(
                parse_public_url(url).is_none(),
                "{url} must not be routable"
            );
        }
        assert!(parse_public_url("https://x.com/name/status/1").is_some());
        assert!(parse_public_url("https://example.com/x").is_some());
    }

    #[test]
    fn media_markdown_escapes_labels_and_requires_http_links() {
        let media = serde_json::json!({
            "media": { "all": [
                { "type": "photo", "url": "https://img.test/a.jpg", "altText": "cat [1] (x)" },
                { "type": "photo", "url": "javascript:alert(1)", "altText": "bad" },
                { "type": "photo", "url": "file:///etc/passwd", "altText": "bad" },
                { "type": "video", "url": "https://img.test/v.mp4", "altText": "" }
            ]}
        });
        let lines: Vec<String> = x_media(&media).into_iter().map(|(line, _)| line).collect();
        assert_eq!(
            lines,
            vec![
                "![cat \\[1\\] \\(x\\)](https://img.test/a.jpg)".to_string(),
                "[video](https://img.test/v.mp4)".to_string(),
            ]
        );
    }
}
