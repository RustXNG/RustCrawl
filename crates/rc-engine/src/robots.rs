//! RFC 9309 robots.txt parser supporting `Allow`, `Disallow`, `Crawl-delay`, and `Sitemap`.

use std::time::Duration;

const MAX_MATCH_STEPS: usize = 4096;

#[derive(Debug, Clone)]
struct Rule {
    pattern: String,
    allow: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Robots {
    rules: Vec<Rule>,
    crawl_delay: Option<Duration>,
    sitemaps: Vec<String>,
    deny_all: bool,
}

impl Robots {
    /// Fail-closed policy used when robots.txt returns 5xx or is unreachable.
    pub fn deny_all() -> Self {
        Self {
            deny_all: true,
            ..Default::default()
        }
    }

    pub fn parse(text: &str, agent: &str) -> Self {
        let target = agent.to_ascii_lowercase();
        let mut sitemaps = Vec::new();
        let mut matched_agent = false;
        let mut spec_rules = Vec::new();
        let mut wild_rules = Vec::new();
        let mut spec_delay = None;
        let mut wild_delay = None;

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Group {
            None,
            Wild,
            Spec,
            Other,
        }
        let mut group = Group::None;
        let mut saw_rule = false;

        for raw in text.lines() {
            let line = raw.split('#').next().unwrap_or("").trim();
            let Some((field, val)) = line.split_once(':') else {
                continue;
            };
            let field = field.trim().to_ascii_lowercase();
            let val = val.trim();
            match field.as_str() {
                "sitemap" if !val.is_empty() && sitemaps.len() < 64 => {
                    sitemaps.push(val.to_string());
                }
                "user-agent" => {
                    if saw_rule {
                        group = Group::None;
                        saw_rule = false;
                    }
                    let ua = val.to_ascii_lowercase();
                    let product = ua.split('/').next().unwrap_or(&ua).trim();
                    if !target.is_empty() && product == target {
                        matched_agent = true;
                        group = Group::Spec;
                    } else if ua == "*" && group != Group::Spec {
                        group = Group::Wild;
                    } else if group == Group::None {
                        group = Group::Other;
                    }
                }
                "allow" | "disallow" => {
                    saw_rule = true;
                    if val.is_empty() {
                        continue;
                    }
                    let rule = Rule {
                        pattern: normalize_percent(val),
                        allow: field == "allow",
                    };
                    match group {
                        Group::Spec => spec_rules.push(rule),
                        Group::Wild => wild_rules.push(rule),
                        _ => {}
                    }
                }
                "crawl-delay" => {
                    saw_rule = true;
                    if let Ok(secs) = val.parse::<f64>()
                        && secs.is_finite()
                        && secs >= 0.0
                    {
                        let d = Duration::from_secs_f64(secs.min(30.0));
                        match group {
                            Group::Spec => spec_delay = Some(d),
                            Group::Wild => wild_delay = Some(d),
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        let (rules, crawl_delay) = if matched_agent {
            (spec_rules, spec_delay)
        } else {
            (wild_rules, wild_delay)
        };
        Self {
            rules,
            crawl_delay,
            sitemaps,
            deny_all: false,
        }
    }

    pub fn sitemaps(&self) -> &[String] {
        &self.sitemaps
    }

    pub fn crawl_delay(&self) -> Option<Duration> {
        self.crawl_delay
    }

    pub fn is_allowed(&self, path_and_query: &str) -> bool {
        if self.deny_all {
            return false;
        }
        let norm = normalize_percent(path_and_query);
        let mut best_len = 0;
        let mut best_allow = true;
        for r in &self.rules {
            if wildcard_match(&r.pattern, &norm, !r.allow) {
                let len = pattern_weight(&r.pattern);
                if len > best_len || (len == best_len && r.allow) {
                    best_len = len;
                    best_allow = r.allow;
                }
            }
        }
        best_allow
    }
}

/// Decodes uppercase/lowercase percent-escapes of non-reserved UTF-8 bytes
/// so `/café` and `/caf%C3%A9` compare identically while keeping `%2F` intact.
fn normalize_percent(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            let b = (hi << 4) | lo;
            if b >= 0x80 || b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
                out.push(b);
                i += 3;
                continue;
            }
            out.push(b'%');
            out.push(bytes[i + 1].to_ascii_uppercase());
            out.push(bytes[i + 2].to_ascii_uppercase());
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Returns the specificity of `pattern`; RFC 9309 weights literal bytes only.
fn pattern_weight(pattern: &str) -> usize {
    pattern
        .bytes()
        .filter(|byte| *byte != b'*' && *byte != b'$')
        .count()
}

fn wildcard_match(pattern: &str, text: &str, on_exhaustion: bool) -> bool {
    let anchored = pattern.ends_with('$');
    let p = if anchored {
        &pattern[..pattern.len() - 1]
    } else {
        pattern
    }
    .as_bytes();
    let t = text.as_bytes();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi = None;
    let mut star_ti = 0usize;
    let mut steps = 0usize;
    while ti < t.len() {
        steps += 1;
        if steps > MAX_MATCH_STEPS {
            return on_exhaustion;
        }
        if pi < p.len() && p[pi] == b'*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
        if pi == p.len() && !anchored {
            return true;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_percent_encoding_and_bounds_backtracking() {
        let r = Robots::parse("User-agent: *\nDisallow: /café\n", "rustcrawl");
        assert!(!r.is_allowed("/caf%C3%A9"));
        assert!(!r.is_allowed("/café"));
        assert!(!Robots::deny_all().is_allowed("/"));

        let mut hostile = String::from("User-agent: *\n");
        for _ in 0..300 {
            hostile.push_str("Disallow: /*");
            hostile.push_str(&"a".repeat(200));
            hostile.push_str("b\n");
        }
        let parsed = Robots::parse(&hostile, "rustcrawl");
        let t0 = std::time::Instant::now();
        let path = format!("/{}", "a".repeat(4000));
        let _ = parsed.is_allowed(&path);
        assert!(t0.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn exhausted_matches_only_restrict_access() {
        let path = format!("/{}", "a".repeat(5000));
        for rules in ["Disallow: /*b$", "Disallow: /\nAllow: /*b$"] {
            assert!(
                !Robots::parse(&format!("User-agent: *\n{rules}"), "rustcrawl").is_allowed(&path)
            );
        }
    }
    #[test]
    fn empty_specific_rules_override_wildcards() {
        let rules = "User-agent: *\nDisallow: /\nCrawl-delay: 2\nUser-agent: RustCrawl\nDisallow:\nUser-agent: RustCrawl-News\nDisallow: /news";
        let r = Robots::parse(rules, "rustcrawl");
        assert!(r.is_allowed("/news"));
        assert_eq!(r.crawl_delay(), None);
        assert!(!Robots::parse(rules, "example").is_allowed("/news"));

        let versioned = "User-agent: RustCrawl/1.0\nDisallow: /private";
        assert!(!Robots::parse(versioned, "rustcrawl").is_allowed("/private"));
    }

    #[test]
    fn wildcards_and_anchors_do_not_add_specificity() {
        // Equal literal length: the allow rule must win, so the page is reachable.
        let rules = "User-agent: *\nDisallow: /*.pdf$\nAllow: /docs/*.pdf$";
        assert!(Robots::parse(rules, "rustcrawl").is_allowed("/docs/a.pdf"));
        assert!(!Robots::parse(rules, "rustcrawl").is_allowed("/other/a.pdf"));
        assert_eq!(pattern_weight("/*.pdf$"), 5);
        assert_eq!(pattern_weight("/docs/*.pdf$"), 10);
        assert_eq!(pattern_weight("$"), 0);
    }

    #[test]
    fn keeps_long_and_late_rules() {
        let path = format!("/{}", "a".repeat(300));
        let r = Robots::parse(
            &format!(
                "User-agent: *\nDisallow: {path}\n{}Disallow: /late",
                "Disallow: /other\n".repeat(1024)
            ),
            "rustcrawl",
        );
        assert!(!r.is_allowed(&path));
        assert!(!r.is_allowed("/late"));
        assert!(r.is_allowed(&path[..256]));
    }
}
