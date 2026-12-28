use memchr::{memchr, memchr_iter, memchr2, memmem};
use serde::{Deserialize, Serialize};
use url::Url;

use super::embedded::{closing_tag, starts_ci, word_after};
use super::waf::{WafAssessment, WafVendor, assess_response_with_content, plain_host_path};

/// Bodies above this size are never parsed as JSON; a hostile payload could
/// otherwise expand into a multi-hundred-megabyte value tree.
const MAX_JUDGE_JSON_BYTES: usize = 1024 * 1024;
/// Excerpts only need the head of a body; markup is stripped from this many bytes.
const MAX_EXCERPT_BYTES: usize = 64 * 1024;
const EXCERPT_CHARS: usize = 300;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailKind {
    #[default]
    None,
    InvalidUrl,
    NotFound,
    NetworkError,
    Timeout,
    RateLimited,
    Blocked,
    LoginRequired,
    Thin,
    Empty,
    UnsupportedType,
    SelectNoMatch,
    SectionNoMatch,
    TablesNoMatch,
}

pub const fn exit_code(kind: FailKind) -> i32 {
    match kind {
        FailKind::None => 0,
        FailKind::InvalidUrl => 2,
        FailKind::Timeout | FailKind::NetworkError | FailKind::RateLimited => 3,
        FailKind::Blocked => 4,
        FailKind::LoginRequired => 5,
        FailKind::Thin
        | FailKind::Empty
        | FailKind::SelectNoMatch
        | FailKind::SectionNoMatch
        | FailKind::TablesNoMatch => 6,
        FailKind::NotFound | FailKind::UnsupportedType => 1,
    }
}

pub const fn is_retryable(kind: FailKind) -> bool {
    matches!(
        kind,
        FailKind::Timeout | FailKind::NetworkError | FailKind::RateLimited
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptRecord {
    pub tier: String,
    pub identity: Option<String>,
    pub status: u16,
    pub elapsed_ms: u64,
    pub outcome: String,
    pub error_kind: FailKind,
    pub waf_vendor: Option<String>,
}

#[derive(Debug, Clone, Copy)]
pub struct JudgeInput<'a> {
    pub url: &'a str,
    pub status: u16,
    pub headers: &'a [(String, String)],
    pub raw_body: &'a str,
    pub markdown: &'a str,
    pub title: &'a str,
    pub visible_chars: usize,
    pub visible_weight: usize,
    pub is_remnant: bool,
    pub is_whole: bool,
    pub repeated_words: usize,
    pub script_count: u64,
    pub used_data: bool,
    pub tier: &'a str,
    pub js_clean: bool,
    pub browser_verified_same: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Judgement {
    pub ok: bool,
    pub kind: FailKind,
    pub escalate: bool,
    pub body_excerpt: String,
    pub reason: String,
}

pub fn judge_extraction(input: &JudgeInput<'_>) -> Judgement {
    judge(input, None)
}

pub(crate) fn judge_html_extraction(input: &JudgeInput<'_>, waf: WafAssessment) -> Judgement {
    judge(input, Some(waf))
}

fn judge(input: &JudgeInput<'_>, waf: Option<WafAssessment>) -> Judgement {
    let decide = |kind, escalate, reason: &str| Judgement {
        ok: kind == FailKind::None,
        kind,
        escalate,
        // Only failures surface an excerpt; computing it on success is wasted work.
        body_excerpt: if kind != FailKind::None {
            excerpt(input)
        } else {
            String::new()
        },
        reason: reason.into(),
    };
    if plain_host_path(input.url).is_none()
        && !Url::parse(input.url)
            .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some())
    {
        return decide(FailKind::InvalidUrl, false, "Expected an HTTP or HTTPS URL");
    }

    let raw = input.raw_body.trim();
    let markdown = input.markdown.trim();
    let content_type = input
        .headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("content-type"))
        .map_or("", |(_, value)| {
            value.split(';').next().unwrap_or("").trim()
        })
        .to_ascii_lowercase();
    let json = content_type == "application/json"
        || content_type.ends_with("+json")
        || raw.starts_with(['{', '[']);
    let data = (json && raw.len() <= MAX_JUDGE_JSON_BYTES)
        .then(|| serde_json::from_str::<serde_json::Value>(raw).ok())
        .flatten();
    let code = content_type.starts_with("text/x-")
        || matches!(
            content_type.as_str(),
            "application/javascript"
                | "text/javascript"
                | "application/xml"
                | "text/xml"
                | "text/css"
                | "text/csv"
        )
        || ((markdown.starts_with("```") || markdown.starts_with("~~~"))
            && markdown.lines().nth(1).is_some_and(|line| {
                !line.trim_start().starts_with("```") && !line.trim_start().starts_with("~~~")
            }));
    let html = waf.is_some() || content_type.contains("html") || looks_like_html(raw);
    let assessment = waf.unwrap_or_else(|| {
        let waf_body = if html || (!code && data.is_none()) {
            input.raw_body
        } else {
            ""
        };
        assess_response_with_content(
            input.url,
            input.status,
            input.headers,
            waf_body,
            input.title,
            input.visible_weight,
        )
    });
    if assessment.is_login_wall {
        return decide(FailKind::LoginRequired, false, assessment.signal);
    }
    if assessment.vendor != WafVendor::None {
        return decide(FailKind::Blocked, false, assessment.signal);
    }

    match input.status {
        0 => return decide(FailKind::NetworkError, false, "No HTTP response"),
        404 | 410 => return decide(FailKind::NotFound, false, "Resource not found"),
        407 => {
            return decide(
                FailKind::NetworkError,
                false,
                "Proxy authentication required",
            );
        }
        408 | 504 => return decide(FailKind::Timeout, false, "HTTP request timed out"),
        429 => return decide(FailKind::RateLimited, false, "Rate limited"),
        403 | 405 | 406 | 423 | 451 => {
            return decide(FailKind::Blocked, false, "HTTP access refused");
        }
        204 | 205 => return decide(FailKind::Empty, false, "HTTP response has no content"),
        200..=299 => {}
        300..=599 => {
            return decide(
                FailKind::NetworkError,
                false,
                "HTTP response did not succeed",
            );
        }
        _ => return decide(FailKind::NetworkError, false, "Unexpected HTTP status"),
    }

    let title = input.title.trim().to_ascii_lowercase();
    let short_page = input.visible_chars < 350 && markdown.chars().take(350).count() < 350;
    let first_line = short_page.then(|| {
        markdown
            .lines()
            .next()
            .unwrap_or("")
            .trim_start_matches('#')
            .trim()
            .to_ascii_lowercase()
    });
    let error_label = if html || (!code && data.is_none()) {
        error_page(&title).or_else(|| first_line.as_deref().and_then(error_page))
    } else {
        None
    };
    if let Some(kind) = error_label {
        return decide(kind, false, "Response presents an error page");
    }
    if let Some(kind) = data.as_ref().and_then(json_failure) {
        return decide(kind, false, "Response presents a JSON error");
    }
    if input.is_remnant {
        return decide(
            FailKind::Thin,
            !input.js_clean,
            "Extraction is a page remnant",
        );
    }
    if content_type.starts_with("image/")
        || content_type.starts_with("audio/")
        || content_type.starts_with("video/")
        || content_type.starts_with("font/")
        || matches!(
            content_type.as_str(),
            "application/zip" | "application/octet-stream" | "application/wasm"
        )
    {
        return decide(
            FailKind::UnsupportedType,
            false,
            "Unsupported response content type",
        );
    }
    if data.is_none() && !code && first_line.as_deref().is_some_and(shell_text) {
        return decide(
            FailKind::Thin,
            !input.js_clean,
            "Response presents a loading or JavaScript shell",
        );
    }
    if !markdown.chars().any(|c| c.is_alphanumeric()) {
        return decide(
            FailKind::Empty,
            !input.js_clean,
            "No meaningful extracted content",
        );
    }

    let verified = input.js_clean || input.browser_verified_same;
    let weight = if input.visible_weight == 0 {
        input.visible_chars
    } else {
        input.visible_weight
    };
    let repetition = short_page
        && input.repeated_words >= 8
        // `repeated_words` is measured in the same kernel's word units.
        && input.repeated_words.saturating_mul(2) >= rc_native::word_count(markdown.as_bytes());
    let meaningful_data = data.as_ref().is_some_and(|value| match value {
        serde_json::Value::Null => false,
        serde_json::Value::Array(values) => !values.is_empty(),
        serde_json::Value::Object(values) => !values.is_empty(),
        serde_json::Value::String(value) => !value.trim().is_empty(),
        _ => true,
    });
    if json && data.is_some() && !meaningful_data && !html {
        return decide(FailKind::Empty, false, "JSON response has no content");
    }
    let min_weight = if verified {
        6
    } else if input.is_whole {
        32
    } else {
        72
    };
    if !meaningful_data
        && !code
        && (weight < min_weight
            || repetition
            || (short_page
                && input.script_count >= 6
                && !input.used_data
                && !verified
                && weight < 120))
    {
        return decide(FailKind::Thin, !verified, "Extracted content is too thin");
    }

    decide(FailKind::None, false, "Content extracted")
}

fn looks_like_html(body: &str) -> bool {
    let end = body
        .char_indices()
        .nth(512)
        .map_or(body.len(), |(at, _)| at);
    let prefix = &body[..end];
    memchr_iter(b'<', prefix.as_bytes()).any(|at| {
        [
            "!doctype html",
            "html",
            "head",
            "body",
            "title",
            "main",
            "noscript",
        ]
        .iter()
        .any(|marker| starts_ci(prefix, at + 1, marker))
    })
}

fn error_page(label: &str) -> Option<FailKind> {
    use FailKind::*;
    let label = label.trim_matches(|c: char| c == '!' || c == '.' || c.is_whitespace());
    match label {
        "404"
        | "404 not found"
        | "page not found"
        | "not found"
        | "this page does not exist"
        | "ページが見つかりません"
        | "this site can’t be reached" => Some(NotFound),
        "403" | "403 forbidden" | "access denied" | "request blocked" | "forbidden" => {
            Some(Blocked)
        }
        "401" | "401 unauthorized" | "unauthorized" | "authentication required" => {
            Some(LoginRequired)
        }
        "too many requests" | "429 too many requests" | "rate limit exceeded" => Some(RateLimited),
        "gateway timeout" | "504 gateway timeout" => Some(Timeout),
        "error"
        | "internal server error"
        | "500 internal server error"
        | "bad gateway"
        | "502 bad gateway"
        | "service unavailable"
        | "503 service unavailable"
        | "something went wrong" => Some(NetworkError),
        _ => Option::None,
    }
}

fn shell_text(label: &str) -> bool {
    let label = label.trim_end_matches(['.', '!', '…']);
    matches!(
        label,
        "loading" | "please wait" | "requires javascript" | "読み込み中"
    ) || label.starts_with("please enable javascript")
        || label.starts_with("you need to enable javascript")
        || label.starts_with("javascript is required")
}

fn json_failure(value: &serde_json::Value) -> Option<FailKind> {
    let error = value
        .get("error")
        .filter(|value| !value.is_null() && **value != false);
    let has_errors = value
        .get("errors")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|errors| {
            !errors.is_empty() && value.get("data").is_none_or(serde_json::Value::is_null)
        });
    let status = value
        .get("status")
        .or_else(|| value.get("statusCode"))
        .or_else(|| error.and_then(|error| error.get("code")));
    let status_code =
        status.and_then(|status| status.as_u64().or_else(|| status.as_str()?.parse().ok()));
    if value.get("success").and_then(serde_json::Value::as_bool) != Some(false)
        && error.is_none()
        && !has_errors
        && !(status_code.is_some_and(|code| (400..=599).contains(&code))
            && value.get("message").is_some())
    {
        return None;
    }
    Some(match status_code {
        Some(401) => FailKind::LoginRequired,
        Some(403 | 451) => FailKind::Blocked,
        Some(404 | 410) => FailKind::NotFound,
        Some(408 | 504) => FailKind::Timeout,
        Some(429) => FailKind::RateLimited,
        _ => error
            .and_then(serde_json::Value::as_str)
            .or_else(|| value.get("message").and_then(serde_json::Value::as_str))
            .and_then(|message| error_page(&message.to_ascii_lowercase()))
            .unwrap_or(FailKind::NetworkError),
    })
}

/// Returns at most `max` bytes of `text`, trimmed to a UTF-8 boundary.
fn utf8_prefix(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Bounded excerpt: whitespace collapsed, edge `#` runs and controls dropped.
#[derive(Default)]
struct Excerpt {
    out: String,
    chars: usize,
}

impl Excerpt {
    fn is_full(&self) -> bool {
        self.chars == EXCERPT_CHARS
    }

    fn add(&mut self, c: char) {
        if !self.is_full() {
            self.out.push(c);
            self.chars += 1;
        }
    }

    /// Appends the words of `segment`; its end also ends the current word.
    fn push(&mut self, segment: &str) {
        let mut in_word = false;
        // `#` is kept only when something else follows it within the word.
        let mut hashes = 0usize;
        for c in segment.chars() {
            if self.is_full() {
                return;
            }
            if c.is_whitespace() {
                in_word = false;
                hashes = 0;
            } else if c == '#' {
                hashes += usize::from(in_word);
            } else {
                if !in_word {
                    in_word = true;
                    if self.chars > 0 {
                        self.add(' ');
                    }
                }
                for _ in 0..std::mem::take(&mut hashes) {
                    self.add('#');
                }
                if !c.is_control() {
                    self.add(c);
                }
            }
        }
    }

    fn finish(mut self) -> String {
        self.out.truncate(self.out.trim_end().len());
        self.out
    }
}

/// Locates markup that never shows as text, remembering failed searches.
struct Markup<'a> {
    html: &'a str,
    no_comment_end_from: usize,
    no_closer_from: usize,
    no_tag_end: bool,
}

impl<'a> Markup<'a> {
    fn new(html: &'a str) -> Self {
        Self {
            html,
            no_comment_end_from: usize::MAX,
            no_closer_from: usize::MAX,
            no_tag_end: false,
        }
    }

    /// Returns the end of a comment or script/style element starting at `at`.
    fn hidden_end(&mut self, at: usize) -> Option<usize> {
        let bytes = self.html.as_bytes();
        if bytes[at..].starts_with(b"<!--") {
            let body = at + 4;
            if body >= self.no_comment_end_from {
                return None;
            }
            let end = memmem::find(&bytes[body..], b"-->").map(|i| body + i + 3);
            if end.is_none() {
                self.no_comment_end_from = body;
            }
            return end;
        }
        let name = ["script", "style"].into_iter().find(|name| {
            starts_ci(self.html, at + 1, name) && !word_after(self.html, at + 1 + name.len())
        })?;
        let after = at + 1 + name.len();
        if after >= self.no_closer_from {
            return None;
        }
        let end = memchr(b'>', &bytes[after..]).and_then(|gt| {
            let body = after + gt + 1;
            closing_tag(self.html, body, bytes.len(), &["script", "style"], false)
                .map(|(_, end)| end)
        });
        if end.is_none() {
            self.no_closer_from = after;
        }
        end
    }

    /// Returns the end of the non-empty `<...>` tag starting at `at`.
    fn tag_end(&mut self, at: usize) -> Option<usize> {
        if self.no_tag_end {
            return None;
        }
        let bytes = self.html.as_bytes();
        let mut next = at + 1;
        while let Some(i) = memchr2(b'<', b'>', &bytes[next..]) {
            let found = next + i;
            if bytes[found] == b'>' {
                return (found > at + 1).then_some(found + 1);
            }
            // A `>` inside hidden markup does not close the tag.
            next = self.hidden_end(found).unwrap_or(found + 1);
        }
        self.no_tag_end = true;
        None
    }
}

/// Feeds the text of `html` to `excerpt`, treating markup as word breaks.
fn push_visible_text(html: &str, excerpt: &mut Excerpt) {
    let mut markup = Markup::new(html);
    let (mut text, mut pos) = (0, 0);
    while !excerpt.is_full()
        && let Some(i) = memchr(b'<', &html.as_bytes()[pos..])
    {
        let at = pos + i;
        match markup.hidden_end(at).or_else(|| markup.tag_end(at)) {
            Some(end) => {
                excerpt.push(&html[text..at]);
                text = end;
                pos = end;
            }
            None => pos = at + 1,
        }
    }
    excerpt.push(&html[text..]);
}

fn excerpt(input: &JudgeInput<'_>) -> String {
    let mut excerpt = Excerpt::default();
    if !input.markdown.trim().is_empty() {
        excerpt.push(input.markdown);
    } else if looks_like_html(input.raw_body) || input.raw_body.trim_start().starts_with('<') {
        push_visible_text(utf8_prefix(input.raw_body, MAX_EXCERPT_BYTES), &mut excerpt);
    } else {
        excerpt.push(input.raw_body);
    }
    excerpt.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(markdown: &str) -> JudgeInput<'_> {
        JudgeInput {
            url: "https://example.com",
            status: 200,
            headers: &[],
            raw_body: markdown,
            markdown,
            title: "",
            visible_chars: markdown.chars().count(),
            visible_weight: markdown.chars().count(),
            is_remnant: false,
            is_whole: false,
            repeated_words: 0,
            script_count: 0,
            used_data: false,
            tier: "http",
            js_clean: false,
            browser_verified_same: false,
        }
    }

    #[test]
    fn statuses_are_typed_even_when_content_looks_valid() {
        for (status, kind, code) in [
            (401, FailKind::LoginRequired, 5),
            (403, FailKind::Blocked, 4),
            (404, FailKind::NotFound, 1),
            (429, FailKind::RateLimited, 3),
            (504, FailKind::Timeout, 3),
            (204, FailKind::Empty, 6),
        ] {
            let judgement = judge_extraction(&JudgeInput {
                status,
                ..page("Valid content.".repeat(10).as_str())
            });
            assert!(!judgement.ok);
            assert_eq!(judgement.kind, kind);
            assert_eq!(exit_code(kind), code);
        }
        assert!(is_retryable(FailKind::RateLimited));
        assert!(!is_retryable(FailKind::Blocked));
        assert_eq!(
            serde_json::to_string(&FailKind::SelectNoMatch).unwrap(),
            "\"select_no_match\""
        );
    }

    #[test]
    fn rich_extraction_keeps_explicit_failures() {
        let markdown =
            "The council approved the library renovation after the public hearing. ".repeat(40);
        let body = format!(
            "<html><script src='/cdn-cgi/challenge-platform/metrics.js'></script><article>{markdown}</article></html>"
        );
        let rich = JudgeInput {
            raw_body: &body,
            title: "Library renovation",
            ..page(&markdown)
        };
        assert!(judge_extraction(&rich).ok);
        for (input, kind) in [
            (
                JudgeInput {
                    title: "Just a moment...",
                    ..rich
                },
                FailKind::Blocked,
            ),
            (
                JudgeInput {
                    url: "https://x.com/i/flow/login",
                    ..rich
                },
                FailKind::LoginRequired,
            ),
            (
                JudgeInput {
                    is_remnant: true,
                    ..rich
                },
                FailKind::Thin,
            ),
        ] {
            assert_eq!(judge_extraction(&input).kind, kind);
        }
    }

    #[test]
    fn clean_js_and_verified_browser_do_not_override_failures() {
        let verified = JudgeInput {
            js_clean: true,
            browser_verified_same: true,
            ..page("Short answer")
        };
        assert!(judge_extraction(&verified).ok);
        for (input, kind) in [
            (
                JudgeInput {
                    title: "Sign in",
                    ..verified
                },
                FailKind::LoginRequired,
            ),
            (
                JudgeInput {
                    title: "404 Not Found",
                    ..verified
                },
                FailKind::NotFound,
            ),
            (
                JudgeInput {
                    is_remnant: true,
                    ..verified
                },
                FailKind::Thin,
            ),
            (
                JudgeInput {
                    markdown: "Please enable JavaScript to continue",
                    ..verified
                },
                FailKind::Thin,
            ),
            (
                JudgeInput {
                    markdown: "",
                    ..verified
                },
                FailKind::Empty,
            ),
        ] {
            assert_eq!(judge_extraction(&input).kind, kind);
        }
    }

    #[test]
    fn whole_page_and_structured_content_have_distinct_thresholds() {
        let input = page("A short announcement is published.");
        assert_eq!(judge_extraction(&input).kind, FailKind::Thin);
        assert!(
            judge_extraction(&JudgeInput {
                is_whole: true,
                ..input
            })
            .ok
        );
        assert!(judge_extraction(&page(r#"{"temperature":22}"#)).ok);
        assert!(judge_extraction(&page("```rs\nfn main() {}\n```")).ok);
        assert_eq!(
            judge_extraction(&page(r#"{"error":"Not found","status":404}"#)).kind,
            FailKind::NotFound
        );
    }

    #[test]
    fn excerpts_strip_markup_and_cap_unicode_characters() {
        let raw_body = format!(
            "<html><style>secret</style><h1>{}</h1></html>",
            "日".repeat(350)
        );
        let result = judge_extraction(&JudgeInput {
            raw_body: &raw_body,
            ..page("")
        });
        assert_eq!(result.body_excerpt.chars().count(), 300);
        assert!(result.body_excerpt.chars().all(|c| c == '日'));
    }

    #[test]
    fn excerpts_skip_hidden_markup_and_collapse_words() {
        for (raw_body, expected) in [
            (
                "<p>## a#b ##</p><!-- <p>x</p> --><SCRIPT>y</style >c <> d < e",
                "a#b c <> d < e",
            ),
            ("<div <!--x>--> y>z <script>unclosed", "z unclosed"),
            ("<a title='<!--'>kept-->b", "<a title=' b"),
            ("<i>a \u{1} b</i> <open", "a  b <open"),
        ] {
            let result = judge_extraction(&JudgeInput {
                raw_body,
                ..page("")
            });
            assert_eq!(result.body_excerpt, expected, "{raw_body}");
        }
        for unit in ["<", "<!--", "<script ", "<style>", "<a <!---->"] {
            let body = format!("<{}", unit.repeat(MAX_EXCERPT_BYTES / unit.len()));
            let started = std::time::Instant::now();
            excerpt(&JudgeInput {
                raw_body: &body,
                ..page("")
            });
            assert!(
                started.elapsed() < std::time::Duration::from_secs(1),
                "{unit}"
            );
        }
    }

    #[test]
    fn successful_pages_carry_no_excerpt() {
        let body = "A long enough article body to pass the thin-content gate. ".repeat(20);
        let result = judge_extraction(&page(&body));
        assert!(result.ok);
        assert!(
            result.body_excerpt.is_empty(),
            "an accepted page must not pay for an excerpt it never reports"
        );
        // A rejected page still reports one.
        assert!(
            !judge_extraction(&page("Please enable JavaScript to continue"))
                .body_excerpt
                .is_empty()
        );
    }

    #[test]
    fn excerpts_scan_at_most_a_utf8_safe_prefix() {
        // A character straddling the 64 KiB cut must not be split.
        let prefix = "a".repeat(MAX_EXCERPT_BYTES - 1);
        let body = format!("{prefix}日{}", "b".repeat(1024));
        let cut = utf8_prefix(&body, MAX_EXCERPT_BYTES);
        assert_eq!(cut.len(), MAX_EXCERPT_BYTES - 1);
        assert!(cut.chars().all(|c| c == 'a'));

        let deep = format!(
            "<html><body>{}</body></html>",
            "x".repeat(MAX_EXCERPT_BYTES * 4)
        );
        let started = std::time::Instant::now();
        let excerpt = judge_extraction(&JudgeInput {
            raw_body: &deep,
            ..page("")
        })
        .body_excerpt;
        assert!(!excerpt.is_empty());
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn oversized_json_bodies_are_not_parsed() {
        // Parsing this would build a value tree far larger than the body.
        let huge = format!(
            r#"{{"status":404,"error":"Not found","pad":"{}"}}"#,
            "x".repeat(MAX_JUDGE_JSON_BYTES)
        );
        let headers = [("content-type".to_string(), "application/json".to_string())];
        let result = judge_extraction(&JudgeInput {
            headers: &headers,
            raw_body: &huge,
            ..page(&huge)
        });
        assert_ne!(
            result.kind,
            FailKind::NotFound,
            "a body past the parse budget must not be interpreted as structured JSON"
        );
    }
}
