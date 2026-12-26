use url::Url;

pub fn is_tracking_param(name: &str) -> bool {
    let mut lower = name.as_bytes().to_vec();
    rc_native::ascii_lower_in_place(&mut lower);
    lower.starts_with(b"utm_")
        || matches!(
            lower.as_slice(),
            b"fbclid"
                | b"gclid"
                | b"msclkid"
                | b"mc_cid"
                | b"mc_eid"
                | b"yclid"
                | b"ref_src"
                | b"igshid"
                | b"_ga"
                | b"mkt_tok"
                | b"_hsenc"
        )
}

/// Normalizes an HTTP(S) URL by removing fragments, credentials, and tracking parameters.
pub fn normalize(raw: &str) -> Option<String> {
    let mut url = Url::parse(raw.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    url.host_str()?;
    url.set_fragment(None);
    let _ = url.set_username("");
    let _ = url.set_password(None);
    if url.query_pairs().any(|(k, _)| is_tracking_param(&k)) {
        let kept: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(k, _)| !is_tracking_param(k))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        if kept.is_empty() {
            url.set_query(None);
        } else {
            let mut pairs = url.query_pairs_mut();
            pairs.clear();
            pairs.extend_pairs(kept.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        }
    }
    Some(url.to_string())
}

pub fn same_origin(a: &Url, b: &Url) -> bool {
    a.origin() == b.origin()
}

pub fn same_or_subdomain(seed: &Url, candidate: &Url) -> bool {
    let (Some(sh), Some(ch)) = (seed.host_str(), candidate.host_str()) else {
        return false;
    };
    let s = sh.trim_end_matches('.').to_ascii_lowercase();
    let c = ch.trim_end_matches('.').to_ascii_lowercase();
    c == s || (c.len() > s.len() && c.ends_with(&s) && c.as_bytes()[c.len() - s.len() - 1] == b'.')
}

pub fn path_and_query(url: &Url) -> String {
    match url.query() {
        Some(q) => format!("{}?{q}", url.path()),
        None => url.path().to_string(),
    }
}

pub fn resolve_href(base: &Url, raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty()
        || t.starts_with('#')
        || t.starts_with("javascript:")
        || t.starts_with("mailto:")
        || t.starts_with("tel:")
        || t.starts_with("data:")
    {
        return None;
    }
    let joined = base.join(t).ok()?;
    normalize(joined.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserves_raw_query_unless_removing_tracking() {
        for url in [
            "https://example.org/?a=%20%2f&bare&x=~",
            "https://example.org/?",
        ] {
            assert_eq!(normalize(url).as_deref(), Some(url));
        }
        assert_eq!(
            normalize("https://example.org/?_GA=a&mkt_tok=b&_hsenc=c&keep=d").unwrap(),
            "https://example.org/?keep=d"
        );
    }
}
