use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::LazyLock;
use std::time::Duration;

use chrono::NaiveDateTime;
use regex::Regex;
use reqwest::{Client, redirect::Policy};
use serde_json::Value;
use url::{Host, Url};

use super::waf::{WafVendor, assess_response};

const MAX_METADATA: usize = 2 * 1024 * 1024;
const MAX_DOCUMENT: usize = 16 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(4);
const USER_AGENT: &str = concat!("RustCrawl/", env!("CARGO_PKG_VERSION"));

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaperId {
    Doi(String),
    Arxiv(String),
    PubMed(String),
    Pmc(String),
    SemanticScholar(String),
    AclAnthology(String),
    OpenAlex(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveResult {
    pub source: &'static str,
    pub attribution: String,
    pub archive_url: String,
    pub archived_at: Option<String>,
    pub title: String,
    pub markdown: String,
    pub html: Option<String>,
    pub pdf_bytes: Option<Vec<u8>>,
}

pub fn extract_paper_identifier(url: &str) -> Option<PaperId> {
    static ARXIV: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(?:[0-9]{4}\.[0-9]{4,5}|[a-z][a-z0-9.\-]*/[0-9]{7})(?:v[1-9][0-9]*)?$")
            .unwrap()
    });
    static DOI: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)(?:^|/)10\.[0-9]{4,9}/[^\s<>\x00-\x1f]+$").unwrap());
    static ACL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(?:[A-Z][0-9]{2}-[0-9]{3,5}|(?:19|20)[0-9]{2}\.[a-z0-9_-]+(?:-[a-z0-9_-]+)?\.[0-9]+)$").unwrap()
    });
    static PREPRINT_VERSION: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"v[1-9][0-9]*$").unwrap());

    let url = public_url(url)?;
    let host = url.host_str()?;
    let path = decode(url.path());
    let path = path.trim_matches('/');
    let path_parts: Vec<_> = path.split('/').collect();
    let digits = |value: &str| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit());
    let strip_pdf = |value: &str| {
        value
            .strip_suffix(".pdf")
            .map(str::to_owned)
            .unwrap_or_else(|| value.to_owned())
    };
    if host_is(host, "arxiv.org") || host_is(host, "arxiv-vanity.com") {
        let (_, id) = path.split_once('/')?;
        let id = strip_pdf(id);
        return ARXIV.is_match(&id).then_some(PaperId::Arxiv(id));
    }
    if matches!(host, "doi.org" | "dx.doi.org") {
        let id = path
            .strip_prefix("10.48550/arxiv.")
            .or_else(|| path.strip_prefix("10.48550/arXiv."));
        if let Some(id) = id.filter(|id| ARXIV.is_match(id)) {
            return Some(PaperId::Arxiv(id.into()));
        }
    }
    if host == "pubmed.ncbi.nlm.nih.gov" && digits(path) {
        return Some(PaperId::PubMed(path.into()));
    }
    if matches!(
        host,
        "www.ncbi.nlm.nih.gov" | "ncbi.nlm.nih.gov" | "pmc.ncbi.nlm.nih.gov"
    ) {
        match path_parts.as_slice() {
            ["pubmed", id, ..] if digits(id) => return Some(PaperId::PubMed((*id).into())),
            ["articles", id, ..] | ["pmc", "articles", id, ..]
                if id.strip_prefix("PMC").is_some_and(digits) =>
            {
                return Some(PaperId::Pmc((*id).into()));
            }
            _ => {}
        }
    }
    if host_is(host, "semanticscholar.org") && path_parts.first() == Some(&"paper") {
        let id = path_parts.iter().rev().find(|part| {
            part.len() == 40 && part.bytes().all(|byte| byte.is_ascii_hexdigit())
                || part.strip_prefix("CorpusID:").is_some_and(digits)
        })?;
        return Some(PaperId::SemanticScholar((*id).into()));
    }
    if host_is(host, "aclanthology.org") || host == "aclanthology.info" {
        let id = strip_pdf(path_parts.last()?);
        return ACL.is_match(&id).then_some(PaperId::AclAnthology(id));
    }
    if host_is(host, "openalex.org")
        && let Some(id) = path_parts
            .last()
            .filter(|id| id.strip_prefix('W').is_some_and(digits))
    {
        return Some(PaperId::OpenAlex((*id).into()));
    }

    let preprint = host_is(host, "biorxiv.org") || host_is(host, "medrxiv.org");
    let find_doi = |text: &str| {
        DOI.find(text)
            .map(|matched| matched.as_str().trim_start_matches('/').to_owned())
    };
    let mut doi = find_doi(path).or_else(|| {
        url.query_pairs()
            .find(|(key, _)| key.eq_ignore_ascii_case("doi"))
            .and_then(|(_, doi)| find_doi(&doi))
    })?;
    if preprint {
        for suffix in [".full.pdf", ".full", ".abstract", ".pdf"] {
            if let Some(trimmed) = doi.strip_suffix(suffix) {
                doi = trimmed.into();
                break;
            }
        }
        doi = PREPRINT_VERSION.replace(&doi, "").into_owned();
    }
    Some(PaperId::Doi(doi))
}

fn decode(path: &str) -> String {
    let escaped = format!("path={}", path.replace('+', "%2B").replace('&', "%26"));
    url::form_urlencoded::parse(escaped.as_bytes())
        .next()
        .map_or_else(String::new, |(_, v)| v.into_owned())
}

fn host_is(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

fn public_url(raw: &str) -> Option<Url> {
    let mut url = Url::parse(raw).ok()?;
    let Host::Domain(host) = url.host()? else {
        return None;
    };
    let host = host.trim_end_matches('.');
    if !matches!(url.scheme(), "http" | "https")
        || url.port().is_some()
        || !host.contains('.')
        || !url.username().is_empty()
        || url.password().is_some()
        || [
            "localhost",
            "local",
            "internal",
            "lan",
            "home.arpa",
            "test",
            "invalid",
            "onion",
        ]
        .iter()
        .any(|domain| host_is(host, domain))
        || url.query_pairs().any(|(key, _)| sensitive_query(&key))
    {
        return None;
    }
    url.set_fragment(None);
    Some(url)
}

fn sensitive_query(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key.starts_with("x-amz-")
        || key.starts_with("x-goog-")
        || matches!(
            key.as_str(),
            "token"
                | "access_token"
                | "auth"
                | "authorization"
                | "api_key"
                | "apikey"
                | "key"
                | "session"
                | "session_id"
                | "password"
                | "password_reset_token"
                | "signature"
                | "sig"
                | "code"
        )
}

fn academic_host(host: &str) -> bool {
    [
        "sciencedirect.com",
        "springer.com",
        "springeropen.com",
        "nature.com",
        "wiley.com",
        "tandfonline.com",
        "journals.sagepub.com",
        "academic.oup.com",
        "cambridge.org",
        "ieee.org",
        "dl.acm.org",
        "jstor.org",
        "pnas.org",
        "science.org",
        "plos.org",
        "frontiersin.org",
        "mdpi.com",
        "biomedcentral.com",
        "cell.com",
        "nejm.org",
        "bmj.com",
        "aps.org",
        "biorxiv.org",
        "medrxiv.org",
        "researchsquare.com",
        "journals.elsevier.com",
    ]
    .iter()
    .any(|domain| host_is(host, domain))
}

pub async fn fetch_archive_fallback(
    client: &Client,
    url: &str,
    timeout_ms: u64,
) -> Option<ArchiveResult> {
    let target = public_url(url)?;
    let paper = extract_paper_identifier(target.as_str());
    let is_academic = target.host_str().is_some_and(academic_host);
    let fetch = async {
        if paper.is_some() || is_academic {
            let window = Duration::from_millis(timeout_ms.saturating_sub(timeout_ms / 3));
            if let Ok(Some(document)) =
                tokio::time::timeout(window, open_copy(client, &target, paper)).await
            {
                return Some(document);
            }
        }
        wayback(client, &target).await
    };
    tokio::time::timeout(Duration::from_millis(timeout_ms), fetch)
        .await
        .ok()
        .flatten()
}

fn endpoint(base: &str, segments: &[&str]) -> Url {
    let mut url = Url::parse(base).expect("fixed HTTPS endpoint");
    url.path_segments_mut()
        .expect("HTTPS URL has a path")
        .pop_if_empty()
        .extend(segments);
    url
}

#[derive(Debug)]
struct Download {
    url: Url,
    content_type: String,
    body: Vec<u8>,
}

async fn fetch(client: &Client, url: Url, max_bytes: usize) -> Option<Download> {
    let origin = url.origin();
    let mut response = client
        .get(url)
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .ok()?;
    if response.status() != reqwest::StatusCode::OK
        || response.url().origin() != origin
        || response
            .content_length()
            .is_some_and(|length| length > max_bytes as u64)
    {
        return None;
    }
    if response
        .headers()
        .get("cf-mitigated")
        .is_some_and(|header| header == "challenge")
    {
        return None;
    }
    let url = response.url().clone();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > max_bytes.saturating_sub(body.len()) {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    (!body.is_empty()).then_some(Download {
        url,
        content_type,
        body,
    })
}

async fn json(client: &Client, url: Url) -> Option<Value> {
    let response = fetch(client, url, MAX_METADATA).await?;
    serde_json::from_slice(&response.body).ok()
}

async fn fetch_public_document(url: Url, max_bytes: usize) -> Option<Download> {
    if url.scheme() != "https" {
        return None;
    }
    let host = url.host_str()?;
    let addrs: Vec<_> = tokio::time::timeout(REQUEST_TIMEOUT, tokio::net::lookup_host((host, 443)))
        .await
        .ok()?
        .ok()?
        .collect();
    if addrs.is_empty() || addrs.iter().any(|addr| !global_address(addr.ip())) {
        return None;
    }
    // Pin checked addresses so a later DNS lookup cannot change the destination.
    let client = Client::builder()
        .redirect(Policy::none())
        .no_proxy()
        .resolve_to_addrs(host, &addrs)
        .build()
        .ok()?;
    fetch(&client, url, max_bytes).await
}

fn global_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => public_ipv4(ip),
        IpAddr::V6(ip) => public_ipv6(ip),
    }
}

fn public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_documentation()
        || a == 0
        || a >= 224
        || (a == 100 && (64..=127).contains(&b))
        || (a == 192 && ((b == 0 && c == 0) || (b == 88 && c == 99)))
        || (a == 198 && (b == 18 || b == 19)))
}

fn public_ipv6(ip: Ipv6Addr) -> bool {
    let [first, second, ..] = ip.segments();
    (first & 0xe000) == 0x2000
        && !(first == 0x2001 && (second < 0x200 || second == 0x0db8))
        && first != 0x2002
        && !(first == 0x3fff && second < 0x1000)
}

#[derive(Default)]
struct OpenCopies {
    doi: Option<String>,
    title: String,
    urls: Vec<(String, &'static str)>,
}

fn field<'a>(value: &'a Value, path: &str) -> &'a str {
    value
        .pointer(path)
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn strings(value: &Value, path: &str) -> Option<String> {
    let value = field(value, path).trim();
    (!value.is_empty()).then(|| value.to_owned())
}

async fn open_copy(client: &Client, target: &Url, paper: Option<PaperId>) -> Option<ArchiveResult> {
    let paper = match paper {
        Some(paper) => paper,
        None => {
            let page = fetch_public_document(target.clone(), MAX_METADATA).await?;
            let html = std::str::from_utf8(&page.body).ok()?;
            let identifier = citation_doi(html)?;
            extract_paper_identifier(&format!("https://doi.org/{identifier}"))?
        }
    };
    let mut known = OpenCopies::default();
    let mut related_doi = None;
    match &paper {
        PaperId::Arxiv(id) => {
            known.urls.extend([
                (format!("https://arxiv.org/html/{id}"), "arXiv"),
                (format!("https://arxiv.org/pdf/{id}"), "arXiv"),
            ]);
            related_doi = Some(format!("10.48550/arXiv.{id}"));
        }
        PaperId::Pmc(id) => known.urls.push((
            format!("https://pmc.ncbi.nlm.nih.gov/articles/{id}/"),
            "PubMed Central",
        )),
        PaperId::AclAnthology(id) => known.urls.push((
            format!("https://aclanthology.org/{id}.pdf"),
            "ACL Anthology",
        )),
        PaperId::Doi(id) => related_doi = Some(id.clone()),
        PaperId::SemanticScholar(id) => {
            known = semantic_scholar(client, id).await.unwrap_or_default();
            related_doi = known.doi.clone();
        }
        PaperId::PubMed(_) | PaperId::OpenAlex(_) => {}
    }
    let mut visited = HashSet::new();
    if let Some(document) = try_open_copies(&known, &mut visited).await {
        return Some(document);
    }
    let open_id = match &paper {
        PaperId::PubMed(id) => Some(format!("pmid:{id}")),
        PaperId::Pmc(id) => Some(format!("pmcid:{id}")),
        PaperId::OpenAlex(id) => Some(id.to_owned()),
        _ => related_doi
            .as_ref()
            .map(|doi| format!("https://doi.org/{doi}")),
    };
    let openalex = async {
        let id = open_id.as_deref()?;
        let api = endpoint("https://api.openalex.org/works/", &[id]);
        json(client, api).await.map(|data| openalex_copies(&data))
    };
    let crossref = async {
        let doi = related_doi.as_deref()?;
        crossref_copies(client, doi).await
    };
    let (openalex, crossref) = tokio::join!(openalex, crossref);
    let need_crossref = related_doi.is_none();
    if let Some(openalex) = openalex {
        if let Some(document) = try_open_copies(&openalex, &mut visited).await {
            return Some(document);
        }
        if need_crossref && let Some(doi) = openalex.doi.as_deref() {
            let crossref = crossref_copies(client, doi).await?;
            return try_open_copies(&crossref, &mut visited).await;
        }
    }
    try_open_copies(&crossref?, &mut visited).await
}

async fn semantic_scholar(client: &Client, id: &str) -> Option<OpenCopies> {
    let mut api = endpoint("https://api.semanticscholar.org/graph/v1/paper/", &[id]);
    api.query_pairs_mut()
        .append_pair("fields", "title,externalIds,openAccessPdf,isOpenAccess");
    let data = json(client, api).await?;
    let urls = strings(&data, "/openAccessPdf/url")
        .into_iter()
        .map(|url| (url, "Semantic Scholar"))
        .collect();
    let doi = strings(&data, "/externalIds/DOI").and_then(|doi| doi_from_identifier(&doi));
    Some(OpenCopies {
        urls,
        doi,
        title: field(&data, "/title").into(),
    })
}

fn doi_from_identifier(identifier: &str) -> Option<String> {
    match extract_paper_identifier(&format!("https://doi.org/{identifier}"))? {
        PaperId::Doi(doi) => Some(doi),
        PaperId::Arxiv(id) => Some(format!("10.48550/arXiv.{id}")),
        _ => None,
    }
}

fn openalex_copies(data: &Value) -> OpenCopies {
    let mut copies = OpenCopies {
        title: field(data, "/title").into(),
        doi: strings(data, "/doi")
            .or_else(|| strings(data, "/ids/doi"))
            .and_then(|url| match extract_paper_identifier(&url)? {
                PaperId::Doi(doi) => Some(doi),
                PaperId::Arxiv(id) => Some(format!("10.48550/arXiv.{id}")),
                _ => None,
            }),
        ..OpenCopies::default()
    };
    let locations = data
        .get("locations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    let preferred = data
        .get("best_oa_location")
        .into_iter()
        .filter(|location| !location.is_null());
    for location in
        preferred.chain(locations.filter(|location| location["is_oa"].as_bool() == Some(true)))
    {
        for path in ["/pdf_url", "/landing_page_url"] {
            if let Some(url) = strings(location, path) {
                copies.urls.push((url, "OpenAlex"));
            }
        }
    }
    if let Some(url) = strings(data, "/open_access/oa_url") {
        copies.urls.push((url, "OpenAlex"));
    }
    copies
}

async fn crossref_copies(client: &Client, doi: &str) -> Option<OpenCopies> {
    let api = endpoint("https://api.crossref.org/works/", &[doi]);
    let data = json(client, api).await?;
    Some(crossref_links(&data["message"]))
}

fn crossref_links(data: &Value) -> OpenCopies {
    let mut copies = OpenCopies {
        title: field(data, "/title/0").into(),
        ..OpenCopies::default()
    };
    let licenses = data["license"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|license| cc_license(field(license, "/URL")))
        .collect::<Vec<_>>();
    for link in data["link"].as_array().into_iter().flatten() {
        let version = field(link, "/content-version");
        let same_version = licenses.iter().any(|license| {
            let applies = field(license, "/content-version");
            let in_force = license
                .pointer("/start/timestamp")
                .and_then(Value::as_i64)
                .is_none_or(|time| time <= chrono::Utc::now().timestamp_millis());
            in_force
                && (matches!(applies, "" | "unspecified")
                    || (!version.is_empty() && applies == version))
        });
        if same_version
            && matches!(
                field(link, "/content-type"),
                "application/pdf" | "text/html" | "application/xhtml+xml"
            )
            && let Some(url) = strings(link, "/URL")
        {
            copies.urls.push((url, "Crossref"));
        }
    }
    copies
}

fn cc_license(raw: &str) -> bool {
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    url.host_str()
        .is_some_and(|host| host_is(host, "creativecommons.org"))
        && (url.path().starts_with("/licenses/") || url.path().starts_with("/publicdomain/"))
}

fn citation_doi(html: &str) -> Option<String> {
    static META: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)<meta\b[^>]*>").unwrap());
    static ATTR: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)\b(name|property|content)\s*=\s*(?:"([^"]*)"|'([^']*)')"#).unwrap()
    });
    for tag in META.find_iter(html) {
        let mut is_doi = false;
        let mut content = "";
        for attr in ATTR.captures_iter(tag.as_str()) {
            let value = attr.get(2).or_else(|| attr.get(3))?.as_str();
            match attr[1].to_ascii_lowercase().as_str() {
                "name" | "property" => {
                    is_doi = value.eq_ignore_ascii_case("citation_doi")
                        || value.eq_ignore_ascii_case("dc.identifier")
                }
                "content" => content = value.trim(),
                _ => {}
            }
        }
        if is_doi {
            let trimmed = content
                .strip_prefix("doi:")
                .or_else(|| content.strip_prefix("https://doi.org/"))
                .unwrap_or(content);
            if let Some(doi) = doi_from_identifier(trimmed) {
                return Some(doi);
            }
        }
    }
    None
}

async fn try_open_copies(copies: &OpenCopies, visited: &mut HashSet<Url>) -> Option<ArchiveResult> {
    for (raw, provider) in copies.urls.iter().take(12) {
        let Some(mut url) = public_url(raw) else {
            continue;
        };
        if url.host_str().is_some_and(|host| host_is(host, "doi.org")) {
            continue;
        }
        if url.scheme() == "http" && url.set_scheme("https").is_err() {
            continue;
        }
        if !visited.insert(url.clone()) {
            continue;
        }
        let Some(download) = fetch_public_document(url, MAX_DOCUMENT).await else {
            continue;
        };
        if let Some(result) = build_result(download, provider, None, &copies.title, None) {
            return Some(result);
        }
    }
    None
}

#[derive(Debug, PartialEq, Eq)]
struct Snapshot {
    timestamp: String,
    date: String,
    original: Url,
}

async fn wayback(client: &Client, original: &Url) -> Option<ArchiveResult> {
    let mut cdx = Url::parse("https://web.archive.org/cdx/search/cdx").expect("fixed URL");
    cdx.query_pairs_mut()
        .append_pair("url", original.as_str())
        .append_pair("output", "json")
        .append_pair("matchType", "exact")
        .append_pair("fl", "timestamp,original,mimetype,statuscode")
        .append_pair("filter", "statuscode:200")
        .append_pair("limit", "-1");
    let data = json(client, cdx).await?;
    let snapshot = latest_snapshot(&data, original)?;
    let replay = Url::parse(&format!(
        "https://web.archive.org/web/{}id_/{}",
        snapshot.timestamp, snapshot.original
    ))
    .ok()?;
    let download = fetch_public_document(replay, MAX_DOCUMENT).await?;
    build_result(
        download,
        "Wayback Machine",
        Some(snapshot.date),
        "",
        Some(&snapshot.original),
    )
}

fn latest_snapshot(data: &Value, requested: &Url) -> Option<Snapshot> {
    let rows = data.as_array()?;
    let header = rows.first()?.as_array()?;
    let column = |name| header.iter().position(|value| value.as_str() == Some(name));
    let timestamp_column = column("timestamp")?;
    let original_column = column("original")?;
    let mime_column = column("mimetype")?;
    let status_column = column("statuscode")?;
    rows.iter()
        .skip(1)
        .filter_map(|row| {
            let read = |index| row.get(index).and_then(Value::as_str);
            if read(status_column)? != "200"
                || !matches!(
                    read(mime_column)?,
                    "text/html" | "application/xhtml+xml" | "application/pdf" | "text/plain"
                )
            {
                return None;
            }
            let original = public_url(read(original_column)?)?;
            if original.host_str() != requested.host_str()
                || original.path() != requested.path()
                || original.query() != requested.query()
            {
                return None;
            }
            let timestamp = read(timestamp_column)?;
            if timestamp.len() != 14 || !timestamp.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            let timestamp_date = NaiveDateTime::parse_from_str(timestamp, "%Y%m%d%H%M%S").ok()?;
            Some(Snapshot {
                timestamp: timestamp.into(),
                date: timestamp_date.date().format("%Y-%m-%d").to_string(),
                original,
            })
        })
        .max_by(|left, right| left.timestamp.cmp(&right.timestamp))
}

fn build_result(
    download: Download,
    provider: &'static str,
    date: Option<String>,
    known_title: &str,
    original: Option<&Url>,
) -> Option<ArchiveResult> {
    let Download {
        url,
        content_type,
        body,
    } = download;
    let source = if date.is_some() {
        "archive"
    } else {
        "open_copy"
    };
    let attribution = if let Some(date) = date.as_deref() {
        format!("Archived by {provider} on {date}")
    } else {
        format!("Open-access copy via {provider}")
    };
    let archive_url = url.to_string();
    let header = format!("> [{attribution}](<{archive_url}>)");
    if body.starts_with(b"%PDF-")
        && body[body.len().saturating_sub(8192)..]
            .windows(5)
            .any(|bytes| bytes == b"%%EOF")
    {
        return Some(ArchiveResult {
            source,
            attribution,
            archive_url,
            archived_at: date,
            title: known_title.into(),
            markdown: header,
            html: None,
            pdf_bytes: Some(body),
        });
    }
    if !matches!(
        content_type.as_str(),
        "text/html" | "application/xhtml+xml" | "text/plain" | ""
    ) {
        return None;
    }
    let html = String::from_utf8(body).ok()?;
    let (title, mut visible) = document_text(&html);
    if !meaningful_document(original.unwrap_or(&url), &html, &title, &visible) {
        return None;
    }
    let title = if title.is_empty() {
        known_title.into()
    } else {
        title
    };
    if !title.is_empty() && visible.starts_with(&title) {
        visible = visible[title.len()..].trim_start().to_owned();
    }
    let heading = if title.is_empty() {
        String::new()
    } else {
        format!("# {title}\n\n")
    };
    Some(ArchiveResult {
        source,
        attribution,
        archive_url,
        archived_at: date,
        title,
        markdown: format!("{header}\n\n{heading}{visible}"),
        html: (content_type != "text/plain").then_some(html),
        pdf_bytes: None,
    })
}

fn meaningful_document(url: &Url, html: &str, title: &str, visible: &str) -> bool {
    if assess_response(url.as_str(), 200, &[], html, title).vendor != WafVendor::None {
        return false;
    }
    let label = title.trim().to_ascii_lowercase();
    let first = visible.lines().next().unwrap_or("").to_ascii_lowercase();
    let denied = [
        "access denied",
        "page not found",
        "404 not found",
        "forbidden",
        "forbidden access",
        "service unavailable",
        "internal server error",
        "wayback machine is unavailable",
    ];
    if denied
        .iter()
        .any(|error| label.starts_with(error) || first.starts_with(error))
    {
        return false;
    }
    if host_is(url.host_str().unwrap_or(""), "arxiv.org")
        && url.path().starts_with("/html/")
        && !html.contains("ltx_document")
        && !html.contains("ltx_title")
        && !html.contains("<article")
    {
        return false;
    }
    visible
        .chars()
        .filter(|character| character.is_alphanumeric())
        .take(48)
        .count()
        >= 48
}

fn document_text(html: &str) -> (String, String) {
    static TITLE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)<title\b[^>]*>(.*?)</title\s*>").unwrap());
    static HIDDEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?is)<!--.*?-->|<(?:head|script|style|noscript|nav|footer)\b[^>]*>.*?</(?:head|script|style|noscript|nav|footer)\s*>").unwrap()
    });
    static BLOCK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)<br\s*/?>|</(?:p|div|li|section|article|h[1-6]|blockquote)\s*>").unwrap()
    });
    static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<[!/a-zA-Z][^>]*>").unwrap());
    static ENTITY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"&(?:#[xX][a-fA-F0-9]+|#[0-9]+|[a-zA-Z][a-zA-Z0-9]+);").unwrap()
    });

    let clean = |text: &str| {
        let text = TAG.replace_all(text, " ");
        ENTITY
            .replace_all(&text, |entity: &regex::Captures<'_>| match &entity[0] {
                "&nbsp;" => " ".into(),
                other => quick_xml::escape::unescape(other)
                    .map_or_else(|_| other.to_owned(), |value| value.into_owned()),
            })
            .into_owned()
    };
    let title = TITLE.captures(html).map_or_else(String::new, |capture| {
        clean(&capture[1])
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    });
    let contents = HIDDEN.replace_all(html, "");
    let contents = BLOCK.replace_all(&contents, "\n");
    let contents = clean(&contents);
    let visible = contents
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    (title, visible)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extracts_paper_identifiers_from_all_supported_url_families() {
        for (url, want) in [
            (
                "https://doi.org/10.1234/a%2Fb",
                PaperId::Doi("10.1234/a/b".into()),
            ),
            (
                "https://www.nature.com/articles/x?doi=10.1038%2Fa",
                PaperId::Doi("10.1038/a".into()),
            ),
            (
                "https://arxiv.org/pdf/hep-th/9901001v2.pdf",
                PaperId::Arxiv("hep-th/9901001v2".into()),
            ),
            (
                "https://doi.org/10.48550/arXiv.2305.00001",
                PaperId::Arxiv("2305.00001".into()),
            ),
            (
                "https://pubmed.ncbi.nlm.nih.gov/42/",
                PaperId::PubMed("42".into()),
            ),
            (
                "https://pmc.ncbi.nlm.nih.gov/articles/PMC1234/pdf/a.pdf",
                PaperId::Pmc("PMC1234".into()),
            ),
            (
                "https://www.semanticscholar.org/paper/title/0123456789abcdef0123456789abcdef01234567",
                PaperId::SemanticScholar("0123456789abcdef0123456789abcdef01234567".into()),
            ),
            (
                "https://aclanthology.org/2024.acl-long.12.pdf",
                PaperId::AclAnthology("2024.acl-long.12".into()),
            ),
            (
                "https://www.biorxiv.org/content/10.1101/2024.01.01.123456v2.full.pdf",
                PaperId::Doi("10.1101/2024.01.01.123456".into()),
            ),
            (
                "https://www.medrxiv.org/content/10.1101/2024.01.01.123456v2",
                PaperId::Doi("10.1101/2024.01.01.123456".into()),
            ),
            (
                "https://openalex.org/W123",
                PaperId::OpenAlex("W123".into()),
            ),
        ] {
            assert_eq!(extract_paper_identifier(url), Some(want), "{url}");
        }
        for url in [
            "https://evilarxiv.org/abs/2401.12345",
            "https://arxiv.org/abs/INVALID",
            "https://localhost/10.1234/test",
        ] {
            assert_eq!(extract_paper_identifier(url), None);
        }
    }

    #[test]
    fn archive_inputs_exclude_internal_hosts_and_credentials() {
        for url in [
            "http://127.0.0.1/path",
            "http://[::1]/path",
            "https://foo.home.arpa/",
            "https://a:b@example.com/",
            "https://example.com:8443/",
            "https://example.com/?access_token=secret",
            "https://example.com/?X-Amz-Signature=secret",
        ] {
            assert!(public_url(url).is_none(), "{url}");
        }
        assert_eq!(
            public_url("https://example.com/a#private")
                .unwrap()
                .as_str(),
            "https://example.com/a"
        );
        for ip in [
            "127.0.0.1",
            "10.0.0.2",
            "100.64.1.1",
            "169.254.169.254",
            "192.0.0.1",
            "198.19.0.1",
            "224.0.0.1",
            "::1",
            "::ffff:192.0.2.1",
            "fd00::1",
            "fe80::1",
            "2001:db8::1",
            "2002::1",
            "3fff:fff::1",
        ] {
            assert!(!global_address(ip.parse().unwrap()), "{ip}");
        }
        assert!(global_address("1.1.1.1".parse().unwrap()));
        assert!(global_address("2606:4700::1111".parse().unwrap()));
    }

    #[test]
    fn cdx_selects_latest_usable_capture_for_exact_url() {
        let input = Url::parse("https://example.com/a?q=42").unwrap();
        let data = json!([
            ["statuscode", "original", "timestamp", "mimetype"],
            [
                "200",
                "http://example.com/a?q=42",
                "20240102122345",
                "text/html"
            ],
            [
                "200",
                "https://example.com/a?q=42",
                "20230202122345",
                "text/html"
            ],
            [
                "200",
                "https://example.com/a?q=42",
                "20250102122345",
                "application/pdf"
            ],
            [
                "301",
                "https://example.com/a?q=42",
                "20260102122345",
                "text/html"
            ],
            [
                "200",
                "https://example.com/a?q=42",
                "20260231122345",
                "text/html"
            ],
            [
                "200",
                "https://example.com/a?q=99",
                "20260103122345",
                "text/html"
            ],
            [
                "200",
                "https://example.com/a?q=42",
                "20260104122345",
                "image/png"
            ]
        ]);
        assert_eq!(
            latest_snapshot(&data, &input),
            Some(Snapshot {
                timestamp: "20250102122345".into(),
                date: "2025-01-02".into(),
                original: input,
            })
        );
    }

    #[test]
    fn considers_explicit_open_copies_only() {
        let data = json!({
            "title": "Paper", "doi": "https://doi.org/10.1234/paper",
            "best_oa_location": {"pdf_url": "https://papers.example.com/1.pdf"},
            "locations": [{"is_oa": false, "pdf_url": "https://paid.example.com/1.pdf"},
                {"is_oa": true, "landing_page_url": "https://free.example.com/1"}]
        });
        let openalex = openalex_copies(&data);
        assert_eq!(openalex.doi, Some("10.1234/paper".into()));
        assert_eq!(openalex.urls.len(), 2);
        let links = json!({
            "title": ["Paper"],
            "license": [{"URL":"https://creativecommons.org/licenses/by/4.0/", "content-version":"vor"}],
            "link":[{"URL":"https://publisher.example.com/1", "content-type":"text/html", "content-version":"am"},
                    {"URL":"https://publisher.example.com/1.pdf","content-type":"application/pdf", "content-version":"vor"}]
        });
        assert_eq!(
            crossref_links(&links).urls,
            vec![("https://publisher.example.com/1.pdf".into(), "Crossref")]
        );
        assert_eq!(
            citation_doi(r#"<meta content="10.1234/xyz" name="citation_doi">"#),
            Some("10.1234/xyz".into())
        );
    }

    #[test]
    fn builds_attributed_results_and_rejects_soft_error_snapshots() {
        let url = Url::parse("https://web.archive.org/web/20250102122345id_/https://example.com/a")
            .unwrap();
        let response = |body: &str| Download {
            url: url.clone(),
            content_type: "text/html".into(),
            body: body.as_bytes().to_vec(),
        };
        let document = response(
            "<html><head><title>Paper</title></head><body><h1>Paper</h1><p>This archived paper includes an explanation of public data collection techniques.</p></body></html>",
        );
        let result = build_result(
            document,
            "Wayback Machine",
            Some("2025-01-02".into()),
            "",
            None,
        )
        .unwrap();
        assert_eq!(result.source, "archive");
        assert_eq!(result.archived_at.as_deref(), Some("2025-01-02"));
        assert!(
            result
                .markdown
                .starts_with("> [Archived by Wayback Machine on 2025-01-02]")
        );
        assert!(result.markdown.contains("an explanation"));
        assert!(result.html.is_some());
        assert!(build_result(response("<title>Access denied</title><p>You are not allowed to access this resource under the site rules.</p>"),
            "Wayback Machine", Some("2025-01-02".into()), "", None).is_none());
        let pdf = Download {
            url,
            content_type: "application/pdf".into(),
            body: b"%PDF-1.7\n%%EOF".to_vec(),
        };
        assert!(
            build_result(pdf, "OpenAlex", None, "Paper", None)
                .unwrap()
                .pdf_bytes
                .is_some()
        );
    }
}
