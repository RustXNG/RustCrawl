//! RFC 9309 robots.txt parser supporting `Allow`, `Disallow`, `Crawl-delay`, and `Sitemap`.

use std::time::Duration;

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
}

impl Robots {
    pub fn parse(text: &str, agent: &str) -> Self {
        let target = agent.to_ascii_lowercase();
        let mut sitemaps = Vec::new();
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
                    if ua == target || (!target.is_empty() && ua.starts_with(&target)) {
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
                        pattern: val.to_string(),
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
        let (rules, crawl_delay) = if !spec_rules.is_empty() || spec_delay.is_some() {
            (spec_rules, spec_delay.or(wild_delay))
        } else {
            (wild_rules, wild_delay)
        };
        Self {
            rules,
            crawl_delay,
            sitemaps,
        }
    }

    pub fn sitemaps(&self) -> &[String] {
        &self.sitemaps
    }

    pub fn crawl_delay(&self) -> Option<Duration> {
        self.crawl_delay
    }

    pub fn is_allowed(&self, path_and_query: &str) -> bool {
        let mut best_len = 0;
        let mut best_allow = true;
        for r in &self.rules {
            if wildcard_match(&r.pattern, path_and_query) {
                let len = r.pattern.len();
                if len > best_len || (len == best_len && r.allow) {
                    best_len = len;
                    best_allow = r.allow;
                }
            }
        }
        best_allow
    }
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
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
    while ti < t.len() {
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
