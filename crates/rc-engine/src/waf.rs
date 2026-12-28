use std::cell::Cell;

use chrono::{DateTime, Utc};
use url::Url;

thread_local! {
    /// Reused lowercase copy of the scanned body prefix.
    static SCAN_BUF: Cell<Vec<u8>> = const { Cell::new(Vec::new()) };
}

/// Splits an `http(s)` URL that `Url` would leave as written, without allocating.
///
/// Returns `None` for anything that needs the full parser.
pub(crate) fn plain_host_path(url: &str) -> Option<(&str, &str)> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let (host, tail) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
    let plain_label = |label: &str| {
        !label.is_empty()
            && !label.starts_with("xn--")
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    // A numeric last label would be parsed as an IPv4 address.
    let named_tld = host
        .rsplit('.')
        .next()
        .is_some_and(|tld| tld.starts_with(|c: char| c.is_ascii_lowercase()));
    if !named_tld || !host.split('.').all(plain_label) {
        return None;
    }
    let path = &tail[..tail.find(['?', '#']).unwrap_or(tail.len())];
    // Escapes and dot segments are rewritten by `Url`.
    let plain_path = !path.contains("/.")
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~/!$&'()*+,;=:@".contains(&b));
    plain_path.then_some((host, if path.is_empty() { "/" } else { path }))
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WafVendor {
    #[default]
    None,
    Cloudflare,
    DataDome,
    Akamai,
    PerimeterX,
    Imperva,
    AwsWaf,
    Fastly,
    Sucuri,
    Kasada,
    Shape,
    QueueIt,
    GenericCaptcha,
    ConsentWall,
    LoginWall,
    AccessWall,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserIdentity {
    Chrome,
    Firefox,
    SafariIos,
}

const CHROME_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const CHROME_ACCEPT: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7";
const CHROME_CLIENT_HINT: &str =
    "\"Google Chrome\";v=\"131\", \"Chromium\";v=\"131\", \"Not_A Brand\";v=\"24\"";
const FIREFOX_UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:133.0) Gecko/20100101 Firefox/133.0";
const SAFARI_IOS_UA: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.1 Mobile/15E148 Safari/604.1";
const DOCUMENT_ACCEPT: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";
const ACCEPT_LANGUAGE: &str = "en-US,en;q=0.9";

impl BrowserIdentity {
    /// Returns the stable lowercase identifier used in configuration and logs.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Chrome => "chrome",
            Self::Firefox => "firefox",
            Self::SafariIos => "safari_ios",
        }
    }

    /// Parses a stored identity, tolerating the names operators actually type.
    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "chrome" | "chromium" => Some(Self::Chrome),
            "firefox" | "gecko" => Some(Self::Firefox),
            "safari" | "safari_ios" | "safari-ios" | "safariios" | "ios" => Some(Self::SafariIos),
            _ => None,
        }
    }

    pub fn user_agent(self) -> &'static str {
        match self {
            Self::Chrome => CHROME_UA,
            Self::Firefox => FIREFOX_UA,
            Self::SafariIos => SAFARI_IOS_UA,
        }
    }

    /// Returns the headers a real browser of this identity sends for a document.
    pub fn headers(self) -> Vec<(&'static str, &'static str)> {
        let accept = match self {
            Self::Chrome => CHROME_ACCEPT,
            Self::Firefox | Self::SafariIos => DOCUMENT_ACCEPT,
        };
        let mut headers = vec![
            ("User-Agent", self.user_agent()),
            ("Accept", accept),
            ("Accept-Language", ACCEPT_LANGUAGE),
        ];
        // Client hints name the branded browser, so only Chrome can claim them.
        if self == Self::Chrome {
            headers.push(("Sec-CH-UA", CHROME_CLIENT_HINT));
            headers.push(("Sec-CH-UA-Mobile", "?0"));
            headers.push(("Sec-CH-UA-Platform", "\"Windows\""));
        }
        headers.extend([
            ("Sec-Fetch-Dest", "document"),
            ("Sec-Fetch-Mode", "navigate"),
            ("Sec-Fetch-Site", "none"),
            ("Sec-Fetch-User", "?1"),
            ("Upgrade-Insecure-Requests", "1"),
        ]);
        headers
    }

    /// Orders retry identities: the preferred one first, then the remaining ones.
    pub fn fallback_sequence(preferred: Option<Self>) -> Vec<Self> {
        let mut sequence = Vec::with_capacity(3);
        sequence.extend(preferred);
        sequence.extend(
            [Self::Chrome, Self::Firefox, Self::SafariIos]
                .into_iter()
                .filter(|identity| Some(*identity) != preferred),
        );
        sequence
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WafAssessment {
    pub vendor: WafVendor,
    pub confidence: u8,
    pub is_challenge: bool,
    pub is_login_wall: bool,
    pub is_consent_wall: bool,
    pub is_automatic_check: bool,
    pub signal: &'static str,
}

#[derive(Clone, Copy, Default)]
struct Evidence {
    score: u8,
    strongest: u8,
    signal: &'static str,
    automatic: bool,
}

impl Evidence {
    fn add(&mut self, weight: u8, signal: &'static str) {
        self.score = self.score.saturating_add(weight);
        if weight > self.strongest {
            self.strongest = weight;
            self.signal = signal;
        }
    }

    fn add_if(&mut self, matched: bool, weight: u8, signal: &'static str) {
        if matched {
            self.add(weight, signal);
        }
    }
}

const WAF_BODY_PREFIX_BYTES: usize = 32 * 1024;
const CLOUDFLARE_TITLES: &[&str] = &["just a moment...", "attention required! | cloudflare"];
const CAPTCHA_TITLES: &[&str] = &[
    "verify you are human",
    "verify that you are human",
    "security verification",
    "captcha",
    "human verification",
];
const CONSENT_TITLES: &[&str] = &[
    "consent required",
    "cookie consent required",
    "privacy choices required",
];
const LOGIN_TITLES: &[&str] = &[
    "log in",
    "login",
    "sign in",
    "authentication required",
    "ログイン",
    "ログインが必要です",
    "log in • reddit",
    "log in to reddit",
    "log in to x",
    "sign in to x",
    "log in to x / x",
    "xにログイン",
    "xにログイン / x",
];
const ACCESS_TITLES: &[&str] = &[
    "access denied",
    "request blocked",
    "forbidden",
    "subscription required",
    "paywall",
    "アクセスが拒否されました",
];
const REDDIT_BLOCK_TITLES: &[&str] = &["whoa there, pardner!", "reddit - access blocked"];
const QUEUE_TITLES: &[&str] = &["you are now in line", "virtual waiting room"];
const AKAMAI_TITLES: &[&str] = &["access denied", "request rejected"];
const SUCURI_TITLES: &[&str] = &["sucuri website firewall - access denied"];

pub fn assess_response(
    url: &str,
    status: u16,
    headers: &[(String, String)],
    body: &str,
    title: &str,
) -> WafAssessment {
    assess_response_with_content(url, status, headers, body, title, 0)
}

/// Scores explicit wall signals and uses extraction weight to qualify body markers.
pub fn assess_response_with_content(
    url: &str,
    status: u16,
    headers: &[(String, String)],
    body: &str,
    title: &str,
    extracted_weight: usize,
) -> WafAssessment {
    use WafVendor::*;

    let title = title.trim();
    let title_is = |markers: &[&str]| {
        markers
            .iter()
            .any(|marker| title.eq_ignore_ascii_case(marker))
    };
    let parsed;
    let (host, path) = match plain_host_path(url) {
        Some(split) => split,
        Option::None => {
            parsed = Url::parse(url).ok();
            (
                parsed.as_ref().and_then(Url::host_str).unwrap_or_default(),
                parsed.as_ref().map_or("", Url::path),
            )
        }
    };
    let host_is = |domain: &str| {
        host == domain
            || host
                .strip_suffix(domain)
                .is_some_and(|base| base.ends_with('.'))
    };
    let x = host_is("x.com") || host_is("twitter.com");
    let reddit = host_is("reddit.com");
    let login_route = (x && matches!(path.trim_end_matches('/'), "/i/flow/login" | "/login"))
        || (reddit && path.trim_end_matches('/') == "/login");
    let google_consent_host = host_is("consent.google.com") || host_is("consent.youtube.com");
    let google_consent_title = (host_is("google.com") || host_is("youtube.com"))
        && (starts_with_ignore_ascii_case(title, "before you continue to")
            || title.starts_with("続行する前に"));
    let cf_title = title_is(CLOUDFLARE_TITLES);
    let anubis_title = title_is(&[
        "making sure you're not a bot!",
        "making sure you’re not a bot!",
    ]);
    let captcha_title = title_is(CAPTCHA_TITLES);
    let access_title = title_is(ACCESS_TITLES);
    let reddit_block_title = reddit && title_is(REDDIT_BLOCK_TITLES);
    let queue_title = title_is(QUEUE_TITLES);
    let akamai_title = title_is(AKAMAI_TITLES);
    let sucuri_title = title_is(SUCURI_TITLES);
    let explicit_header = |name: &str, value: &str| {
        headers.iter().any(|(key, field)| {
            key.eq_ignore_ascii_case(name) && field.trim().eq_ignore_ascii_case(value)
        })
    };
    let cf_mitigated = explicit_header("cf-mitigated", "challenge");
    let aws_challenge = explicit_header("x-amzn-waf-action", "challenge");
    let aws_captcha = explicit_header("x-amzn-waf-action", "captcha");
    let challenge_title =
        cf_title || anubis_title || captcha_title || access_title || akamai_title || sucuri_title;
    let login_title = title_is(LOGIN_TITLES);
    let consent_title = title_is(CONSENT_TITLES);

    if status == 200
        && extracted_weight >= 1_500
        && !(cf_mitigated
            || aws_challenge
            || aws_captcha
            || challenge_title
            || queue_title
            || login_title
            || consent_title
            || login_route
            || reddit_block_title
            || google_consent_host
            || google_consent_title
            || matches!(
                path.trim_end_matches('/'),
                "/login" | "/signin" | "/sign-in"
            )
            || path.starts_with("/i/flow/")
            || (x && title_is(&["x", "twitter", "javascript is not available"])))
    {
        return WafAssessment::default();
    }

    // A zero weight means the caller did not supply evidence of thin content.
    let passive_can_indicate_wall = status != 200
        || body.len() <= WAF_BODY_PREFIX_BYTES
        || (1..400).contains(&extracted_weight)
        || challenge_title
        || cf_mitigated
        || aws_challenge
        || aws_captcha;
    let short = body.len() <= 8_000
        || (body.len() <= WAF_BODY_PREFIX_BYTES && body.chars().take(8_001).count() <= 8_000);
    // Lowercase only the prefix that can hold a marker, and only on first use:
    // a full 32 KiB zero-fill per assessment dominated the hot path.
    let mut scanned: Option<Vec<u8>> = Option::None;
    let mut body_has = |markers: &[&str]| {
        let haystack = scanned.get_or_insert_with(|| {
            let len = body.len().min(WAF_BODY_PREFIX_BYTES);
            let mut buf = SCAN_BUF.take();
            buf.clear();
            buf.extend_from_slice(&body.as_bytes()[..len]);
            buf.make_ascii_lowercase();
            buf
        });
        markers
            .iter()
            .any(|marker| memchr::memmem::find(haystack, marker.as_bytes()).is_some())
    };
    let has_header = |name: &str| {
        headers
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case(name))
    };
    let has_prefix = |prefix: &str| {
        headers
            .iter()
            .any(|(key, _)| starts_with_ignore_ascii_case(key, prefix))
    };
    let server = |value: &str| {
        headers.iter().any(|(key, field)| {
            key.eq_ignore_ascii_case("server")
                && field
                    .as_bytes()
                    .windows(value.len())
                    .any(|part| part.eq_ignore_ascii_case(value.as_bytes()))
        })
    };
    let cookie = |name: &str| {
        headers.iter().any(|(key, field)| {
            key.eq_ignore_ascii_case("set-cookie")
                && field
                    .split_once('=')
                    .is_some_and(|(key, _)| key.trim().eq_ignore_ascii_case(name))
        })
    };

    let mut candidates = [(None, Evidence::default()); 15];
    for (slot, vendor) in candidates.iter_mut().zip([
        Cloudflare,
        DataDome,
        Akamai,
        PerimeterX,
        Imperva,
        AwsWaf,
        Fastly,
        Sucuri,
        Kasada,
        Shape,
        QueueIt,
        GenericCaptcha,
        ConsentWall,
        LoginWall,
        AccessWall,
    ]) {
        let mut ev = Evidence::default();
        match vendor {
            Cloudflare => {
                let platform = if passive_can_indicate_wall {
                    body_has(&["_cf_chl_opt", "/cdn-cgi/challenge-platform/"])
                } else {
                    body_has(&["window._cf_chl_opt"])
                };
                ev.add_if(cf_mitigated, 95, "cf-mitigated");
                ev.add_if(platform, 76, "cloudflare_challenge");
                ev.add_if(cf_title, 70, "cloudflare_title");
                ev.add_if(has_header("cf-ray"), 9, "cf-ray");
                ev.add_if(server("cloudflare"), 7, "cloudflare_server");
                ev.add_if(cookie("cf_clearance"), 5, "cloudflare_cookie");
                ev.automatic = platform && !body_has(&["cf-turnstile", "verify you are human"]);
            }
            DataDome => {
                ev.add_if(has_header("x-datadome"), 18, "x-datadome");
                ev.add_if(has_header("x-datadome-cid"), 12, "x-datadome-cid");
                ev.add_if(cookie("datadome"), 8, "datadome_cookie");
                ev.add_if(
                    body_has(&[
                        "captcha-delivery.com/captcha",
                        "geo.captcha-delivery.com/interstitial",
                    ]),
                    80,
                    "datadome_challenge",
                );
            }
            Akamai => {
                ev.add_if(
                    has_prefix("akamai-") || has_prefix("x-akamai-"),
                    16,
                    "akamai_header",
                );
                ev.add_if(server("akamaighost"), 10, "akamai_server");
                ev.add_if(cookie("_abck"), 8, "akamai_cookie");
                ev.add_if(
                    (akamai_title || status == 403)
                        && body_has(&["errors.edgesuite.net", "reference #"]),
                    68,
                    "akamai_denial",
                );
            }
            PerimeterX => {
                ev.add_if(has_prefix("x-px-"), 22, "perimeterx_header");
                ev.add_if(cookie("_px3"), 10, "perimeterx_cookie");
                ev.add_if(
                    body_has(&["_pxcaptcha", "px-captcha", "captcha.px-cloud.net"]),
                    81,
                    "perimeterx_captcha",
                );
            }
            Imperva => {
                ev.add_if(has_header("x-iinfo"), 16, "x-iinfo");
                ev.add_if(server("imperva"), 9, "imperva_server");
                ev.add_if(
                    body_has(&["incapsula incident id"])
                        || (passive_can_indicate_wall && body_has(&["_incapsula_resource"])),
                    78,
                    "imperva_interstitial",
                );
            }
            AwsWaf => {
                ev.add_if(aws_challenge || aws_captcha, 95, "x-amzn-waf-action");
                ev.add_if(
                    body_has(&[
                        "awswaf.com/challenge.js",
                        "awswaf.com/captcha.js",
                        "window.awswafintegration",
                    ]),
                    76,
                    "aws_waf_interstitial",
                );
                ev.automatic = aws_challenge;
            }
            Fastly => {
                ev.add_if(server("fastly"), 14, "fastly_server");
                ev.add_if(
                    body_has(&[
                        "fastly error: unknown domain",
                        "fastly security error",
                        "fastly waf",
                    ]),
                    72,
                    "fastly_denial",
                );
            }
            Sucuri => {
                ev.add_if(has_header("x-sucuri-id"), 16, "x-sucuri-id");
                ev.add_if(
                    (status == 403 || sucuri_title)
                        && body_has(&["sucuri website firewall", "sucuri cloudproxy"]),
                    78,
                    "sucuri_denial",
                );
            }
            Kasada => {
                ev.add_if(has_prefix("x-kpsdk-"), 19, "kasada_header");
                ev.add_if(
                    body_has(&["ips.js", "kasada"]) && body_has(&["kpsdk", "x-kpsdk-"]),
                    75,
                    "kasada_interstitial",
                );
            }
            Shape => {
                ev.add_if(has_prefix("x-shape-"), 19, "shape_header");
                ev.add_if(
                    body_has(&["shapesecurity", "shape security"])
                        && body_has(&["access denied", "bot detection"]),
                    75,
                    "shape_interstitial",
                );
            }
            QueueIt => {
                ev.add_if(
                    (host_is("queue-it.net") || body_has(&["queue-it.net", "queueittoken"]))
                        && (queue_title
                            || body_has(&["you are now in line", "you are in a queue"])),
                    89,
                    "queue_it_waiting_room",
                );
            }
            GenericCaptcha => {
                ev.add_if(
                    anubis_title
                        || (body_has(&["id=\"anubis_challenge\"", "id='anubis_challenge'"])
                            && body_has(&["id=\"anubis_version\"", "id='anubis_version'"])),
                    82,
                    "anubis_challenge",
                );
                ev.add_if(captcha_title, 76, "captcha_title");
                ev.add_if(
                    (short || matches!(status, 403 | 429 | 503))
                        && body_has(&[
                            "verify that you are human",
                            "verify you are human",
                            "complete the security check",
                            "人間であることを確認",
                        ])
                        && body_has(&["captcha", "security check", "cloudflare", "challenge"]),
                    70,
                    "captcha_prompt",
                );
            }
            ConsentWall => {
                ev.add_if(google_consent_host, 97, "google_consent_host");
                ev.add_if(
                    google_consent_title
                        || (short
                            && (host_is("google.com") || host_is("youtube.com"))
                            && body_has(&[
                                "before you continue to youtube",
                                "before you continue to google",
                                "youtube に進む前に",
                                "google に進む前に",
                            ])),
                    87,
                    "google_consent",
                );
                ev.add_if(consent_title, 74, "consent_required");
            }
            LoginWall => {
                ev.add_if(status == 401, 75, "http_unauthorized");
                ev.add_if(login_route, 90, "login_route");
                ev.add_if(login_title, 75, "login_title");
                ev.add_if(
                    short
                        && body_has(&[
                            "log in to continue",
                            "sign in to continue",
                            "sign in to view this",
                            "ログインして続行",
                            "続行するにはログイン",
                        ]),
                    72,
                    "login_prompt",
                );
                ev.add_if(
                    reddit
                        && short
                        && body_has(&[
                            "log in to reddit",
                            "sign in to reddit",
                            "reddit にログイン",
                            "redditにログイン",
                        ])
                        && body_has(&[
                            "forgot password",
                            "new to reddit",
                            "パスワード",
                            "アカウント",
                        ]),
                    75,
                    "reddit_login",
                );
            }
            AccessWall => {
                ev.add_if(
                    reddit_block_title
                        || (reddit
                            && body_has(&[
                                "blocked by network security",
                                "network security blocked this request",
                                "ネットワークセキュリティによってブロック",
                                "ネットワークセキュリティによりブロック",
                            ])),
                    93,
                    "reddit_security",
                );
                ev.add_if(
                    x && body_has(&[
                        "javascript is disabled in this browser",
                        "javascript is not available",
                        "このブラウザーではjavascriptが無効",
                        "このブラウザではjavascriptが無効",
                        "javascriptが使用できません",
                    ]) && (short || title_is(&["x", "twitter", "javascript is not available"])),
                    84,
                    "x_javascript_required",
                );
                ev.add_if(
                    status == 402 || status == 451 || access_title,
                    75,
                    "access_denied",
                );
                ev.add_if(
                    short
                        && body_has(&[
                            "subscribe to continue reading",
                            "subscribe to read this article",
                            "this content is for subscribers only",
                            "有料会員限定の記事です",
                        ]),
                    73,
                    "subscription_required",
                );
            }
            None => {}
        }

        // Infrastructure headers alone are common on successful responses.
        if ev.strongest >= 55 {
            ev.score = ev.score.saturating_add(match status {
                403 | 429 | 503 => 12,
                202 => 9,
                200 => 4,
                _ => 0,
            });
        }
        *slot = (vendor, ev);
    }
    if let Some(buf) = scanned {
        SCAN_BUF.set(buf);
    }

    candidates.sort_by_key(|(_, evidence)| std::cmp::Reverse((evidence.score, evidence.strongest)));
    let [(vendor, evidence), (_, runner_up), ..] = candidates;
    if evidence.score < 70 {
        return WafAssessment::default();
    }

    // Preserve the denial even when the vendor attribution is ambiguous.
    let vendor = if runner_up.score >= 70 && evidence.score.saturating_sub(runner_up.score) < 8 {
        match vendor {
            ConsentWall | LoginWall | AccessWall => vendor,
            _ if candidates
                .iter()
                .any(|(v, e)| *v == LoginWall && e.score >= 85) =>
            {
                LoginWall
            }
            _ => GenericCaptcha,
        }
    } else {
        vendor
    };
    WafAssessment {
        vendor,
        confidence: evidence.score.min(100),
        is_challenge: !matches!(vendor, ConsentWall | LoginWall | AccessWall),
        is_login_wall: vendor == LoginWall,
        is_consent_wall: vendor == ConsentWall,
        is_automatic_check: evidence.automatic && vendor == candidates[0].0,
        signal: if vendor == candidates[0].0 {
            evidence.signal
        } else {
            "ambiguous_wall"
        },
    }
}

fn starts_with_ignore_ascii_case(text: &str, prefix: &str) -> bool {
    text.as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
}

pub fn parse_retry_after_secs(headers: &[(String, String)]) -> Option<u64> {
    retry_after_at(headers, Utc::now())
}

fn retry_after_at(headers: &[(String, String)], now: DateTime<Utc>) -> Option<u64> {
    headers
        .iter()
        .filter(|(key, _)| key.eq_ignore_ascii_case("retry-after"))
        .find_map(|(_, value)| {
            let value = value.trim();
            if !value.is_empty() && value.bytes().all(|c| c.is_ascii_digit()) {
                return value.parse().ok();
            }
            let date = DateTime::parse_from_rfc2822(value)
                .ok()?
                .with_timezone(&Utc);
            let delta = date - now;
            let seconds = delta.num_seconds();
            Some(if delta <= chrono::TimeDelta::zero() {
                0
            } else {
                (seconds + i64::from(delta.subsec_nanos() > 0)) as u64
            })
        })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    fn header(key: &str, value: &str) -> (String, String) {
        (key.into(), value.into())
    }

    #[test]
    fn infrastructure_alone_is_not_a_wall() {
        let headers = [
            header("CF-Ray", "id"),
            header("Server", "cloudflare"),
            header("Set-Cookie", "cf_clearance=ok"),
        ];
        assert_eq!(
            assess_response("https://example.com", 200, &headers, "", "Story").vendor,
            WafVendor::None
        );
    }

    #[test]
    fn passive_cloudflare_script_leaves_full_article_unblocked() {
        assert_passive_article_allowed("/CDN-CGI/challenge-platform/scripts/jsd/main.js");
    }

    #[test]
    fn passive_imperva_script_leaves_full_article_unblocked() {
        assert_passive_article_allowed("/_Incapsula_Resource");
    }

    fn assert_passive_article_allowed(script: &str) {
        let prose =
            "Readers had a different view of the city after the river reopened. ".repeat(800);
        let body = format!(r#"<script src="{script}"></script><article>{prose}</article>"#);
        let url = "https://example.com/story";
        assert_eq!(
            assess_response(url, 200, &[], &body, "Story"),
            WafAssessment::default()
        );
        for weight in [400, 1_499, 1_500, prose.len()] {
            assert_eq!(
                assess_response_with_content(url, 200, &[], &body, "Story", weight),
                WafAssessment::default()
            );
        }
        let short = format!(
            r#"<script src="{script}"></script><article>{}</article>"#,
            &prose[..2_000]
        );
        assert_eq!(
            assess_response_with_content(url, 200, &[], &short, "Story", 2_000),
            WafAssessment::default()
        );
    }

    #[test]
    fn explicit_cloudflare_challenges_remain_blocked() {
        let url = "https://example.com/story";
        let headers = [header("CF-Mitigated", " Challenge ")];
        let platform = "<script src='/cdn-cgi/challenge-platform/test.js'></script>";
        for (status, headers, body, title, weight) in [
            (403, &[][..], platform, "", 2_000),
            (200, &headers[..], "", "Story", 2_000),
            (200, &[][..], "", "Just a moment...", 2_000),
            (200, &[][..], "<script>const _CF_CHL_OPT={}</script>", "", 0),
        ] {
            let result = assess_response_with_content(url, status, headers, body, title, weight);
            assert_eq!(result.vendor, WafVendor::Cloudflare);
            assert!(result.is_challenge);
        }
    }

    #[test]
    fn recognizes_anubis_challenge_title_and_markup() {
        let body = r#"<script id="anubis_version" type="application/json"></script>
            <script id="anubis_challenge" type="application/json"></script>"#;
        for (body, title, weight) in [
            (body, "", 500),
            ("", "Making sure you're not a bot!", 1_500),
        ] {
            let result =
                assess_response_with_content("https://example.com", 200, &[], body, title, weight);
            assert_eq!(result.signal, "anubis_challenge");
            assert!(result.is_challenge);
        }
    }

    #[test]
    fn bounded_body_scan_accepts_a_split_utf8_character() {
        let script = "<script>window._cf_chl_opt={}</script>";
        let padding = " ".repeat(WAF_BODY_PREFIX_BYTES - script.len() - 1);
        let body = format!("{script}{padding}日");
        assert!(!body.is_char_boundary(WAF_BODY_PREFIX_BYTES));
        assert!(assess_response("https://example.com", 403, &[], &body, "").is_challenge);
    }

    #[test]
    fn aws_action_outweighs_cloudflare_infrastructure() {
        let headers = [
            header("CF-Ray", "id"),
            header("Server", "cloudflare"),
            header("X-Amzn-Waf-Action", "challenge"),
        ];
        let result = assess_response("https://example.com", 202, &headers, "", "");
        assert_eq!(result.vendor, WafVendor::AwsWaf);
        assert!(result.is_challenge && result.is_automatic_check);
    }

    #[test]
    fn competing_challenge_signals_remain_blocked() {
        let headers = [
            header("cf-mitigated", "challenge"),
            header("x-amzn-waf-action", "captcha"),
        ];
        let result = assess_response("https://example.com", 403, &headers, "", "");
        assert_eq!(result.vendor, WafVendor::GenericCaptcha);
        assert!(result.is_challenge);
    }

    #[test]
    fn recognizes_site_specific_walls() {
        let cases = [
            (
                "https://x.com/user",
                "このブラウザーではJavaScriptが無効",
                "",
                WafVendor::AccessWall,
            ),
            ("https://x.com/i/flow/login", "", "", WafVendor::LoginWall),
            (
                "https://old.reddit.com/r/rust",
                "ネットワークセキュリティによってブロック",
                "",
                WafVendor::AccessWall,
            ),
            (
                "https://www.youtube.com/watch?v=id",
                "",
                "Before you continue to YouTube",
                WafVendor::ConsentWall,
            ),
            (
                "https://example.com",
                "Subscribe to continue reading",
                "",
                WafVendor::AccessWall,
            ),
        ];
        for (url, body, title, vendor) in cases {
            assert_eq!(assess_response(url, 200, &[], body, title).vendor, vendor);
        }
    }

    #[test]
    fn plain_url_split_agrees_with_the_url_parser() {
        for url in [
            "https://x.com",
            "http://old.reddit.com/r/rust/?a=1#f",
            "https://x.com/i/flow/login",
            "https://a-b.example.co/p;x=1,(y)!$&'*+:@~_",
            "https://www.youtube.com/watch?v=a b",
            "https://example.com?/login",
        ] {
            let (host, path) = plain_host_path(url).expect(url);
            let parsed = Url::parse(url).unwrap();
            assert_eq!(Some(host), parsed.host_str(), "{url}");
            assert_eq!(path, parsed.path(), "{url}");
        }
        for url in [
            "HTTPS://x.com",
            "https://X.com",
            "https://user@x.com",
            "https://x.com:443/",
            "https://127.1/",
            "https://x.com./",
            "https://xn--a.com/",
            "https://x.com/a/../login",
            "https://x.com/%2e%2e/login",
            "https://x.com/a b",
            "https://x.com\\login",
            "https://日本.jp/",
            "ftp://x.com/",
            "https:///x",
            "not a url",
        ] {
            assert_eq!(plain_host_path(url), None, "{url}");
        }
    }

    #[test]
    fn retry_after_accepts_dates_and_delta_seconds() {
        let now = DateTime::parse_from_rfc3339("2015-10-21T07:27:59.500Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            retry_after_at(
                &[header("Retry-After", "Wed, 21 Oct 2015 07:28:00 GMT")],
                now
            ),
            Some(1)
        );
        assert_eq!(
            retry_after_at(
                &[header("retry-after", "Wed, 21 Oct 2015 07:27:00 GMT")],
                now
            ),
            Some(0)
        );
        assert_eq!(
            retry_after_at(
                &[header("Retry-After", "-1"), header("retry-after", " 42 ")],
                now
            ),
            Some(42)
        );
        assert_eq!(
            retry_after_at(&[header("retry-after", "invalid")], now),
            None
        );
    }

    #[test]
    fn identity_profiles_carry_complete_browser_headers() {
        for identity in [
            BrowserIdentity::Chrome,
            BrowserIdentity::Firefox,
            BrowserIdentity::SafariIos,
        ] {
            let headers = identity.headers();
            let names = headers.iter().map(|(name, _)| *name).collect::<Vec<_>>();
            for required in [
                "User-Agent",
                "Accept",
                "Accept-Language",
                "Sec-Fetch-Dest",
                "Sec-Fetch-Mode",
                "Sec-Fetch-Site",
                "Sec-Fetch-User",
                "Upgrade-Insecure-Requests",
            ] {
                assert!(names.contains(&required), "{identity:?} lacks {required}");
            }
            assert_eq!(
                names.iter().collect::<BTreeSet<_>>().len(),
                names.len(),
                "{identity:?} repeats a header"
            );
            let agent = headers
                .iter()
                .find(|(name, _)| *name == "User-Agent")
                .map(|(_, value)| *value);
            assert_eq!(agent, Some(identity.user_agent()));
            assert!(!identity.user_agent().contains("HeadlessChrome"));
            for (name, value) in &headers {
                assert!(!value.trim().is_empty(), "{name} is empty");
            }
            assert_eq!(
                names.contains(&"Sec-CH-UA"),
                identity == BrowserIdentity::Chrome
            );
            assert_eq!(
                names.contains(&"Sec-CH-UA-Mobile"),
                identity == BrowserIdentity::Chrome
            );
            assert_eq!(
                names.contains(&"Sec-CH-UA-Platform"),
                identity == BrowserIdentity::Chrome
            );
        }
    }

    #[test]
    fn identity_rotation_starts_preferred_without_duplicates() {
        assert_eq!(
            BrowserIdentity::fallback_sequence(None),
            vec![
                BrowserIdentity::Chrome,
                BrowserIdentity::Firefox,
                BrowserIdentity::SafariIos
            ]
        );
        for preferred in [
            BrowserIdentity::Chrome,
            BrowserIdentity::Firefox,
            BrowserIdentity::SafariIos,
        ] {
            let sequence = BrowserIdentity::fallback_sequence(Some(preferred));
            assert_eq!(sequence.first(), Some(&preferred));
            assert_eq!(sequence.len(), 3);
            for (index, identity) in sequence.iter().enumerate() {
                assert!(!sequence[index + 1..].contains(identity), "{sequence:?}");
            }
        }
        for identity in [
            BrowserIdentity::Chrome,
            BrowserIdentity::Firefox,
            BrowserIdentity::SafariIos,
        ] {
            assert_eq!(
                BrowserIdentity::from_str_opt(identity.as_str()),
                Some(identity)
            );
        }
        assert_eq!(
            BrowserIdentity::from_str_opt(" SAFARI-IOS "),
            Some(BrowserIdentity::SafariIos)
        );
        assert_eq!(BrowserIdentity::from_str_opt("curl"), None);
    }
}
