//! CLI front-end for the 5-tier pipeline: `auto`, `map`, and `daemon` subcommands.

use std::borrow::Cow;
use std::io::{BufRead, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rc_engine::cache::CachePolicy;
use rc_engine::daemon;
use rc_engine::judge::{AttemptRecord, FailKind};
use rc_engine::pipeline::{
    AutoContext, AutoOpts, AutoReport, AutoTier, OutputFormat, SliceView, run_auto_batch_parallel,
    run_auto_one, validate_auto_opts,
};
use rc_engine::sitemap::{DiscoverOpts, discover_site};
use rc_engine::{FetchClient, FetchConfig};
use serde_json::{Value, json};

const MAX_DATA_FILE_BYTES: usize = 16 * 1024 * 1024;
const MAX_STDIN_LINE_BYTES: usize = 16 * 1024 * 1024;
const MAX_STDIN_TARGETS: usize = 100_000;
const MAX_STDIN_TOTAL_BYTES: usize = 128 * 1024 * 1024;
const IO_BUF_CAPACITY: usize = 64 * 1024;
const DEFAULT_MAP_LIMIT: usize = 100;

const AUTO_HELP: &str = "\
rustcrawl auto — adaptive 5-tier extraction (HTTP -> sandbox -> browser -> headed -> archive)

USAGE:
  rustcrawl auto <url|file>... [OPTIONS]

OUTPUT:
  --format md|json|text|html   Output format (default md)
  --md | --json | --text       Format shorthands (mutually exclusive)
  --fields NAME,NAME           Keep only these JSON keys (implies --json)
  --out PATH                   Atomic write to file, 1-line JSON receipt on stdout
  --wrap-untrusted             Wrap output in untrusted-content markers
  --keep-title                 Keep the page <title> in output

VIEW (mutually exclusive):
  --outline                    Heading outline of the page
  --section SPEC               One section, e.g. \"## Results\" or \"results\"
  --query TEXT                 Relevance-ranked passages around TEXT
  --tables                     Extract GFM tables (TSV with --text)
  --links                      One link per line
  --select CSS                 CSS-select a fragment (e.g. \"article p\")

BUDGETS:
  --max-chars N                Truncate output to N characters
  --token-budget N             Truncate output to ~N tokens

FETCHING:
  --stdin                      Read targets from stdin: plain URLs or JSONL
                               objects with \"url\" (kept in the report's search)
  --concurrency N              Parallel fetches, 1..=16 (default 4)
  --checkpoint PATH            Resume batch; append completed URLs
  --method get|post            HTTP method (default get)
  --data BODY|@PATH            Request body; @PATH reads a file (max 16 MiB, implies POST)
  --tier auto|http|browser|headed  Force a pipeline tier (default auto)
  --timeout-ms N               Per-target timeout (default 30000)
  --prefer-markdown            Prefer text/markdown content negotiation
  --wait-for CSS               Browser tier: wait for a CSS selector
  --header \"Name: value\"       Custom header (repeatable)
  --cookie \"a=1; b=2\"          Cookie header
  --state-file PATH            Browser storage state JSON
  --token-file HOST=PATH       Owner-only token, HTTPS HTTP tier only (repeatable)
  --archive-fallback           Retry via archive.org on failure
  --by-hand                    Interactive fallback prompt on hard failures
  --no-js                      Disable the JS sandbox tier
  --no-daemon                  Skip the shared Chrome daemon

CACHE:
  --max-age-hours N            N>0: max age; 0: refresh; -1: cache-only; omitted: default
  --cache-dir PATH             Cache directory
  --no-cache                   Bypass the cache entirely

NETWORK:
  --public-only                Block private/loopback targets (default)
  --allow-private              Allow private targets
  --proxy URL                  Egress proxy, http/https/socks5/socks5h (repeatable;
                               env: RUSTCRAWL_PROXIES, then RUSTCRAWL_PROXY)

EXIT CODES:
  0 ok | 1 not found/unsupported | 2 invalid usage/URL | 3 network/timeout
  4 blocked | 5 login required | 6 thin or empty extraction
";

fn print_auto_help() {
    print!("{AUTO_HELP}");
}

#[derive(Debug)]
struct AutoArgs {
    targets: Vec<String>,
    opts: AutoOpts,
    out: Option<PathBuf>,
    stdin: bool,
    secrets: Vec<String>,
}

fn parse_usize(flag: &str, raw: &str) -> Result<usize, String> {
    raw.parse::<usize>()
        .map_err(|_| format!("{flag} requires a non-negative integer"))
}

fn view_conflict(first: &str, second: &str) -> String {
    format!("view options are mutually exclusive: --{first} conflicts with --{second}")
}

fn set_view(
    cur: &mut Option<(String, SliceView)>,
    name: &str,
    view: SliceView,
) -> Result<(), String> {
    match cur {
        Some((prev, _)) if prev != name => Err(view_conflict(prev, name)),
        Some(_) => Ok(()),
        None => {
            *cur = Some((name.to_string(), view));
            Ok(())
        }
    }
}

fn parse_auto(args: &[String]) -> Result<AutoArgs, String> {
    let mut targets: Vec<String> = Vec::new();
    let mut opts = AutoOpts::default();
    let mut out = None;
    let mut stdin = false;
    let mut secrets: Vec<String> = Vec::new();
    let mut format: Option<OutputFormat> = None;
    let mut view: Option<(String, SliceView)> = None;
    let mut fields_set = false;

    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].clone();
        let (name, inline) = match arg.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n.to_string(), Some(v.to_string())),
            _ => (arg.clone(), None),
        };
        let take_value = |flag: &str, i: &mut usize| -> Result<String, String> {
            if let Some(v) = inline.clone() {
                return Ok(v);
            }
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| format!("{flag} requires a value"))
        };
        let mut i_next = i;
        let res: Result<(), String> = (|| {
            match name.as_str() {
                "-h" | "--help" => {
                    print_auto_help();
                    std::process::exit(0);
                }
                "--md" | "--json" | "--text" | "--format" => {
                    let f = if name == "--format" {
                        let v = take_value("--format", &mut i_next)?;
                        match v.as_str() {
                            "md" | "markdown" => OutputFormat::Md,
                            "json" => OutputFormat::Json,
                            "text" => OutputFormat::Text,
                            "html" => OutputFormat::Html,
                            _ => return Err("--format expects md, json, text, or html".into()),
                        }
                    } else {
                        match name.as_str() {
                            "--json" => OutputFormat::Json,
                            "--text" => OutputFormat::Text,
                            _ => OutputFormat::Md,
                        }
                    };
                    if let Some(prev) = format
                        && prev != f
                    {
                        return Err("--md/--json/--text/--format are mutually exclusive".into());
                    }
                    format = Some(f);
                }
                "--outline" => set_view(&mut view, "outline", SliceView::Outline)?,
                "--tables" => set_view(&mut view, "tables", SliceView::Tables)?,
                "--links" => set_view(&mut view, "links", SliceView::Links)?,
                "--section" => {
                    let v = take_value("--section", &mut i_next)?;
                    set_view(&mut view, "section", SliceView::Section(v))?;
                }
                "--query" => {
                    let v = take_value("--query", &mut i_next)?;
                    set_view(&mut view, "query", SliceView::Query(v))?;
                }
                "--select" => {
                    let v = take_value("--select", &mut i_next)?;
                    set_view(&mut view, "select", SliceView::Select(v))?;
                }
                "--fields" => {
                    let v = take_value("--fields", &mut i_next)?;
                    opts.fields = v
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                    fields_set = !opts.fields.is_empty();
                }
                "--out" => {
                    out = Some(PathBuf::from(take_value("--out", &mut i_next)?));
                }
                "--wrap-untrusted" => opts.wrap_untrusted = true,
                "--keep-title" => opts.keep_title = true,
                "--max-chars" => {
                    opts.max_chars = Some(parse_usize(
                        "--max-chars",
                        &take_value("--max-chars", &mut i_next)?,
                    )?);
                }
                "--token-budget" => {
                    opts.token_budget = Some(parse_usize(
                        "--token-budget",
                        &take_value("--token-budget", &mut i_next)?,
                    )?);
                }
                "--stdin" => stdin = true,
                "--concurrency" => {
                    let n =
                        parse_usize("--concurrency", &take_value("--concurrency", &mut i_next)?)?;
                    if !(1..=16).contains(&n) {
                        return Err("--concurrency must be within 1..=16".into());
                    }
                    opts.concurrency = n;
                }
                "--checkpoint" => {
                    opts.checkpoint = Some(PathBuf::from(take_value("--checkpoint", &mut i_next)?));
                }
                "--method" => {
                    let v = take_value("--method", &mut i_next)?.to_ascii_lowercase();
                    match v.as_str() {
                        "get" => opts.method = "GET".into(),
                        "post" => opts.method = "POST".into(),
                        _ => return Err("--method expects get or post".into()),
                    }
                }
                "--data" => {
                    let v = take_value("--data", &mut i_next)?;
                    let body = if let Some(p) = v.strip_prefix('@') {
                        let meta = std::fs::metadata(p)
                            .map_err(|_| "--data file is unreadable".to_string())?;
                        if meta.len() > MAX_DATA_FILE_BYTES as u64 {
                            return Err("--data file exceeds the 16 MiB cap".into());
                        }
                        std::fs::read_to_string(p)
                            .map_err(|_| "--data file is unreadable".to_string())?
                    } else {
                        v.clone()
                    };
                    opts.data = Some(body);
                    opts.method = "POST".into();
                    secrets.push(v);
                }
                "--tier" => {
                    let v = take_value("--tier", &mut i_next)?;
                    opts.tier = match v.as_str() {
                        "auto" => AutoTier::Auto,
                        "http" => AutoTier::Http,
                        "browser" => AutoTier::Browser,
                        "headed" => AutoTier::Headed,
                        _ => return Err("--tier expects auto, http, browser, or headed".into()),
                    };
                }
                "--timeout-ms" => {
                    let v = take_value("--timeout-ms", &mut i_next)?;
                    opts.timeout_ms = v
                        .parse::<u64>()
                        .map_err(|_| "--timeout-ms requires a non-negative integer".to_string())?;
                }
                "--prefer-markdown" => opts.prefer_markdown = true,
                "--wait-for" => {
                    opts.wait_for = Some(take_value("--wait-for", &mut i_next)?);
                }
                "--header" => {
                    let v = take_value("--header", &mut i_next)?;
                    let (n, val) = v
                        .split_once(':')
                        .ok_or_else(|| "--header expects `Name: value`".to_string())?;
                    opts.headers
                        .push((n.trim().to_string(), val.trim().to_string()));
                    secrets.push(val.trim().to_string());
                }
                "--cookie" => {
                    let v = take_value("--cookie", &mut i_next)?;
                    secrets.push(v.clone());
                    opts.cookie = Some(v);
                }
                "--state-file" => {
                    opts.state_file = Some(PathBuf::from(take_value("--state-file", &mut i_next)?));
                }
                "--token-file" => {
                    let v = take_value("--token-file", &mut i_next)?;
                    let (host, path) = v
                        .split_once('=')
                        .ok_or_else(|| "--token-file expects HOST=PATH".to_string())?;
                    opts.token_files
                        .push((host.trim().to_string(), PathBuf::from(path)));
                }
                "--archive-fallback" => opts.archive_fallback = true,
                "--by-hand" => opts.by_hand = true,
                "--no-js" => opts.no_js = true,
                "--no-daemon" => opts.no_daemon = true,
                "--max-age-hours" => {
                    let v = take_value("--max-age-hours", &mut i_next)?;
                    let n: i64 = v
                        .parse()
                        .map_err(|_| "--max-age-hours requires an integer".to_string())?;
                    opts.cache_policy = match n {
                        0 => CachePolicy::Refresh,
                        -1 => CachePolicy::CacheOnly,
                        n if n > 0 => CachePolicy::MaxAgeHours(n),
                        _ => return Err("--max-age-hours must be -1, 0, or positive".into()),
                    };
                }
                "--cache-dir" => {
                    opts.cache_dir = Some(PathBuf::from(take_value("--cache-dir", &mut i_next)?));
                }
                "--no-cache" => opts.cache_policy = CachePolicy::Disabled,
                "--public-only" => opts.public_only = true,
                "--allow-private" => opts.allow_private = true,
                "--proxy" => {
                    let v = take_value("--proxy", &mut i_next)?;
                    secrets.push(v.clone());
                    opts.proxies.push(v);
                }
                other if !other.starts_with('-') => {
                    targets.push(arg.clone());
                }
                other => return Err(format!("unknown option: {other}")),
            }
            Ok(())
        })();
        res.map_err(|e| redact(&e, &secrets))?;
        i = i_next + 1;
    }

    opts.format = format.unwrap_or(if fields_set {
        OutputFormat::Json
    } else {
        OutputFormat::Md
    });
    opts.view = view.map(|(_, v)| v).unwrap_or(SliceView::None);
    if opts.proxies.is_empty()
        && let Some(env) = env_proxies()
    {
        opts.proxies = env;
    }
    Ok(AutoArgs {
        targets,
        opts,
        out,
        stdin,
        secrets,
    })
}

fn env_proxies() -> Option<Vec<String>> {
    if let Ok(list) = std::env::var("RUSTCRAWL_PROXIES") {
        let parsed: Vec<String> = list
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if !parsed.is_empty() {
            return Some(parsed);
        }
    }
    std::env::var("RUSTCRAWL_PROXY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| vec![s])
}

/// Masks secret flag values so validation errors never echo credentials.
fn redact(msg: &str, secrets: &[String]) -> String {
    let mut out = msg.to_string();
    for s in secrets.iter().filter(|s| !s.is_empty()) {
        if out.contains(s.as_str()) {
            out = out.replace(s.as_str(), "[redacted]");
        }
    }
    out
}

/// Strips secret flag values from report fields before JSON serialization.
fn redact_report(report: &mut AutoReport, secrets: &[String]) {
    if secrets.is_empty() {
        return;
    }
    if let Some(msg) = report.error_message.take() {
        report.error_message = Some(redact(&msg, secrets));
    }
    if let Some(excerpt) = report.body_excerpt.take() {
        report.body_excerpt = Some(redact(&excerpt, secrets));
    }
}

fn fail_kind_name(kind: FailKind) -> String {
    format!("{kind:?}")
}

fn parse_stdin_target(line: &str) -> Result<Option<(String, Option<Value>)>, String> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return Ok(None);
    }
    if trimmed.starts_with('{') {
        let val: Value =
            serde_json::from_str(trimmed).map_err(|e| format!("stdin JSONL parse error: {e}"))?;
        let url = val
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| "stdin JSONL object missing \"url\"".to_string())?
            .to_string();
        return Ok(Some((url, Some(val))));
    }
    Ok(Some((trimmed.to_string(), None)))
}

fn read_stdin_targets_from(
    mut reader: impl BufRead,
    out: &mut Vec<(String, Option<Value>)>,
) -> Result<(), String> {
    let mut line = String::new();
    let mut total_bytes = 0usize;
    loop {
        line.clear();
        let n = (&mut reader)
            .take((MAX_STDIN_LINE_BYTES + 1) as u64)
            .read_line(&mut line)
            .map_err(|e| format!("stdin read error: {e}"))?;
        if n == 0 {
            break;
        }
        total_bytes = total_bytes.saturating_add(n);
        if total_bytes > MAX_STDIN_TOTAL_BYTES {
            return Err("stdin input exceeds the 128 MiB cap".into());
        }
        if line.len() > MAX_STDIN_LINE_BYTES {
            return Err("stdin line exceeds 16 MiB cap".into());
        }
        if let Some(target) = parse_stdin_target(&line)? {
            if out.len() >= MAX_STDIN_TARGETS {
                return Err(format!(
                    "stdin target count exceeds the {MAX_STDIN_TARGETS} cap"
                ));
            }
            out.push(target);
        }
    }
    Ok(())
}

fn read_stdin_targets(out: &mut Vec<(String, Option<Value>)>) -> Result<(), String> {
    let stdin = std::io::stdin();
    read_stdin_targets_from(stdin.lock(), out)
}

struct AtomicTempWriter {
    path: PathBuf,
    temp: PathBuf,
    writer: Option<BufWriter<std::fs::File>>,
    bytes: u64,
    committed: bool,
}

impl AtomicTempWriter {
    fn create(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        let mut nonce = [0u8; 8];
        getrandom::fill(&mut nonce).map_err(|e| format!("temp name: {e}"))?;
        let suffix: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("out");
        let temp = path.with_file_name(format!(".{name}.{suffix}.tmp"));
        let mut opts = std::fs::OpenOptions::new();
        // create_new (O_CREAT | O_EXCL) refuses to follow symlinks, even dangling ones.
        opts.write(true).create_new(true);
        let file = opts
            .open(&temp)
            .map_err(|e| format!("write {}: {e}", temp.display()))?;
        Ok(Self {
            path: path.to_path_buf(),
            temp,
            writer: Some(BufWriter::with_capacity(IO_BUF_CAPACITY, file)),
            bytes: 0,
            committed: false,
        })
    }

    fn write_all(&mut self, buf: &[u8]) -> Result<(), String> {
        let writer = self.writer.as_mut().expect("writer active");
        writer
            .write_all(buf)
            .map_err(|e| format!("write {}: {e}", self.temp.display()))?;
        self.bytes = self.bytes.saturating_add(buf.len() as u64);
        Ok(())
    }

    fn commit(mut self) -> Result<u64, String> {
        let mut writer = self.writer.take().expect("writer active");
        writer
            .flush()
            .map_err(|e| format!("write {}: {e}", self.temp.display()))?;
        let file = writer
            .into_inner()
            .map_err(|e| format!("write {}: {}", self.temp.display(), e.error()))?;
        file.sync_all()
            .map_err(|e| format!("write {}: {e}", self.temp.display()))?;
        drop(file);
        std::fs::rename(&self.temp, &self.path)
            .map_err(|e| format!("rename {}: {e}", self.path.display()))?;
        self.committed = true;
        Ok(self.bytes)
    }
}

impl Drop for AtomicTempWriter {
    fn drop(&mut self) {
        if !self.committed {
            let _ = std::fs::remove_file(&self.temp);
        }
    }
}

/// Writes bytes to a sibling temp file, then renames over `path`.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<usize, String> {
    rc_engine::pipeline::write_atomic_file(path, bytes)?;
    Ok(bytes.len())
}

fn write_json_str(out: &mut Vec<u8>, s: &str, native: bool) {
    out.push(b'"');
    let bytes = s.as_bytes();
    let mut pos = 0;
    while pos < bytes.len() {
        let rem = &bytes[pos..];
        let adv = if native && rem.len() >= 32 {
            rc_native::find_json_escape(rem)
        } else {
            let mut i = 0;
            while i < rem.len() {
                let b = rem[i];
                if b < 0x20 || b == b'"' || b == b'\\' {
                    break;
                }
                i += 1;
            }
            i
        };
        if adv > 0 {
            out.extend_from_slice(&bytes[pos..pos + adv]);
            pos += adv;
            if pos >= bytes.len() {
                break;
            }
        }
        let b = bytes[pos];
        match b {
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            0x08 => out.extend_from_slice(b"\\b"),
            0x0c => out.extend_from_slice(b"\\f"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            c => {
                const HEX: &[u8; 16] = b"0123456789abcdef";
                out.extend_from_slice(&[
                    b'\\',
                    b'u',
                    b'0',
                    b'0',
                    HEX[(c >> 4) as usize],
                    HEX[(c & 0x0f) as usize],
                ]);
            }
        }
        pos += 1;
    }
    out.push(b'"');
}

fn write_opt_str(out: &mut Vec<u8>, val: Option<&str>, native: bool) {
    match val {
        Some(s) => write_json_str(out, s, native),
        None => out.extend_from_slice(b"null"),
    }
}

fn write_u64(out: &mut Vec<u8>, mut n: u64) {
    if n == 0 {
        out.push(b'0');
        return;
    }
    let mut tmp = [0u8; 20];
    let mut i = tmp.len();
    while n > 0 {
        i -= 1;
        tmp[i] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    out.extend_from_slice(&tmp[i..]);
}

fn fail_kind_json(kind: FailKind) -> &'static [u8] {
    match kind {
        FailKind::None => b"\"none\"",
        FailKind::InvalidUrl => b"\"invalid_url\"",
        FailKind::NotFound => b"\"not_found\"",
        FailKind::NetworkError => b"\"network_error\"",
        FailKind::Timeout => b"\"timeout\"",
        FailKind::RateLimited => b"\"rate_limited\"",
        FailKind::Blocked => b"\"blocked\"",
        FailKind::LoginRequired => b"\"login_required\"",
        FailKind::Thin => b"\"thin\"",
        FailKind::Empty => b"\"empty\"",
        FailKind::UnsupportedType => b"\"unsupported_type\"",
        FailKind::SelectNoMatch => b"\"select_no_match\"",
        FailKind::SectionNoMatch => b"\"section_no_match\"",
        FailKind::TablesNoMatch => b"\"tables_no_match\"",
    }
}

fn write_attempts(out: &mut Vec<u8>, attempts: &[AttemptRecord], native: bool) {
    out.push(b'[');
    for (idx, attempt) in attempts.iter().enumerate() {
        // Exhaustive destructure keeps field parity enforced by the compiler.
        let AttemptRecord {
            tier,
            identity,
            status,
            elapsed_ms,
            outcome,
            error_kind,
            waf_vendor,
        } = attempt;
        if idx > 0 {
            out.push(b',');
        }
        out.extend_from_slice(b"{\"tier\":");
        write_json_str(out, tier, native);
        out.extend_from_slice(b",\"identity\":");
        write_opt_str(out, identity.as_deref(), native);
        out.extend_from_slice(b",\"status\":");
        write_u64(out, u64::from(*status));
        out.extend_from_slice(b",\"elapsed_ms\":");
        write_u64(out, *elapsed_ms);
        out.extend_from_slice(b",\"outcome\":");
        write_json_str(out, outcome, native);
        out.extend_from_slice(b",\"error_kind\":");
        out.extend_from_slice(fail_kind_json(*error_kind));
        out.extend_from_slice(b",\"waf_vendor\":");
        write_opt_str(out, waf_vendor.as_deref(), native);
        out.push(b'}');
    }
    out.push(b']');
}

/// Serializes `AutoReport` directly with AVX2 string-escape scanning.
fn write_report_json(out: &mut Vec<u8>, report: &AutoReport) {
    // Exhaustive destructure keeps field parity enforced by the compiler.
    let AutoReport {
        ok,
        url,
        final_url,
        source,
        tier,
        status,
        elapsed_ms,
        title,
        markdown,
        text,
        html,
        negotiated_markdown,
        truncated,
        query_matched,
        attempts,
        error_kind,
        error_message,
        waf_vendor,
        description,
        author,
        published_at,
        modified_at,
        canonical_url,
        language,
        site_name,
        page_type,
        links_count,
        links,
        tables,
        outline,
        retryable,
        body_excerpt,
        archived_at,
        archive_url,
        search,
        xxh64,
        simhash64,
        parse_us,
    } = report;

    let native = rc_native::native_active();
    let extra = markdown.len()
        + text.as_deref().map_or(0, str::len)
        + html.as_deref().map_or(0, str::len)
        + 512;
    out.reserve(extra);

    out.extend_from_slice(if *ok {
        b"{\"ok\":true,\"url\":"
    } else {
        b"{\"ok\":false,\"url\":"
    });
    write_json_str(out, url, native);
    out.extend_from_slice(b",\"final_url\":");
    write_opt_str(out, final_url.as_deref(), native);
    out.extend_from_slice(b",\"source\":");
    write_opt_str(out, source.as_deref(), native);
    out.extend_from_slice(b",\"tier\":");
    write_opt_str(out, tier.as_deref(), native);
    out.extend_from_slice(b",\"status\":");
    match status {
        Some(s) => write_u64(out, u64::from(*s)),
        None => out.extend_from_slice(b"null"),
    }
    out.extend_from_slice(b",\"elapsed_ms\":");
    write_u64(out, *elapsed_ms);
    out.extend_from_slice(b",\"title\":");
    write_json_str(out, title, native);
    out.extend_from_slice(b",\"markdown\":");
    write_json_str(out, markdown, native);
    out.extend_from_slice(b",\"text\":");
    write_opt_str(out, text.as_deref(), native);
    out.extend_from_slice(b",\"html\":");
    write_opt_str(out, html.as_deref(), native);
    out.extend_from_slice(if *negotiated_markdown {
        b",\"negotiated_markdown\":true,\"truncated\":"
    } else {
        b",\"negotiated_markdown\":false,\"truncated\":"
    });
    out.extend_from_slice(if *truncated { b"true" } else { b"false" });
    out.extend_from_slice(b",\"query_matched\":");
    match query_matched {
        Some(true) => out.extend_from_slice(b"true"),
        Some(false) => out.extend_from_slice(b"false"),
        None => out.extend_from_slice(b"null"),
    }
    out.extend_from_slice(b",\"attempts\":");
    write_attempts(out, attempts, native);
    out.extend_from_slice(b",\"error_kind\":");
    out.extend_from_slice(fail_kind_json(*error_kind));
    out.extend_from_slice(b",\"error_message\":");
    write_opt_str(out, error_message.as_deref(), native);
    out.extend_from_slice(b",\"waf_vendor\":");
    write_opt_str(out, waf_vendor.as_deref(), native);
    out.extend_from_slice(b",\"description\":");
    write_opt_str(out, description.as_deref(), native);
    out.extend_from_slice(b",\"author\":");
    write_opt_str(out, author.as_deref(), native);
    out.extend_from_slice(b",\"published_at\":");
    write_opt_str(out, published_at.as_deref(), native);
    out.extend_from_slice(b",\"modified_at\":");
    write_opt_str(out, modified_at.as_deref(), native);
    out.extend_from_slice(b",\"canonical_url\":");
    write_opt_str(out, canonical_url.as_deref(), native);
    out.extend_from_slice(b",\"language\":");
    write_opt_str(out, language.as_deref(), native);
    out.extend_from_slice(b",\"site_name\":");
    write_opt_str(out, site_name.as_deref(), native);
    out.extend_from_slice(b",\"page_type\":");
    write_opt_str(out, page_type.as_deref(), native);
    out.extend_from_slice(b",\"links_count\":");
    match links_count {
        Some(n) => write_u64(out, *n as u64),
        None => out.extend_from_slice(b"null"),
    }
    out.extend_from_slice(b",\"links\":");
    match links {
        Some(items) => {
            out.push(b'[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                write_json_str(out, item, native);
            }
            out.push(b']');
        }
        None => out.extend_from_slice(b"null"),
    }
    out.extend_from_slice(b",\"tables\":");
    match tables {
        Some(t) => serde_json::to_writer(&mut *out, t).expect("tables serialize"),
        None => out.extend_from_slice(b"null"),
    }
    out.extend_from_slice(b",\"outline\":");
    match outline {
        Some(o) => serde_json::to_writer(&mut *out, o).expect("outline serialize"),
        None => out.extend_from_slice(b"null"),
    }
    out.extend_from_slice(if *retryable {
        b",\"retryable\":true,\"body_excerpt\":"
    } else {
        b",\"retryable\":false,\"body_excerpt\":"
    });
    write_opt_str(out, body_excerpt.as_deref(), native);
    out.extend_from_slice(b",\"archived_at\":");
    write_opt_str(out, archived_at.as_deref(), native);
    out.extend_from_slice(b",\"archive_url\":");
    write_opt_str(out, archive_url.as_deref(), native);
    out.extend_from_slice(b",\"search\":");
    match search {
        Some(s) => serde_json::to_writer(&mut *out, s).expect("search serializes"),
        None => out.extend_from_slice(b"null"),
    }
    out.extend_from_slice(b",\"xxh64\":");
    write_opt_str(out, xxh64.as_deref(), native);
    out.extend_from_slice(b",\"simhash64\":");
    write_opt_str(out, simhash64.as_deref(), native);
    out.extend_from_slice(b",\"parse_us\":");
    match parse_us {
        Some(n) => write_u64(out, *n),
        None => out.extend_from_slice(b"null"),
    }
    out.push(b'}');
}

fn append_report_line(buf: &mut Vec<u8>, report: &AutoReport, fields: &[String]) {
    if fields.is_empty() {
        write_report_json(buf, report);
    } else {
        serde_json::to_writer(&mut *buf, &report.to_json_value(fields))
            .expect("AutoReport serializes into a byte buffer");
    }
    buf.push(b'\n');
}

fn json_line(v: &Value) -> String {
    serde_json::to_string(v).unwrap_or_default()
}

fn render_report_text<'a>(report: &'a AutoReport, opts: &AutoOpts) -> Cow<'a, str> {
    match opts.format {
        OutputFormat::Html => Cow::Borrowed(report.html.as_deref().unwrap_or(&report.markdown)),
        OutputFormat::Text => match &opts.view {
            SliceView::Tables => report
                .tables
                .as_ref()
                .map(|t| {
                    Cow::Owned(
                        t.iter()
                            .map(|x| x.tsv.as_str())
                            .collect::<Vec<_>>()
                            .join("\n\n"),
                    )
                })
                .unwrap_or(Cow::Borrowed("")),
            // finalize_report stores the formatted outline and link list in markdown.
            SliceView::Outline | SliceView::Links => Cow::Borrowed(&report.markdown),
            _ => Cow::Borrowed(report.text.as_deref().unwrap_or(&report.markdown)),
        },
        _ => Cow::Borrowed(&report.markdown),
    }
}

/// Outline/section/tables slice markdown structure, so the pipeline must run
/// in Md even when the CLI renders text; the CLI maps the result back.
fn pipeline_format(opts: &AutoOpts) -> OutputFormat {
    if opts.format == OutputFormat::Text
        && matches!(
            opts.view,
            SliceView::Outline | SliceView::Section(_) | SliceView::Tables
        )
    {
        OutputFormat::Md
    } else {
        opts.format
    }
}

pub fn run_auto(args: &[String]) {
    let parsed = match parse_auto(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };
    let limit = if parsed.stdin || parsed.targets.len() > 1 {
        parsed.opts.concurrency
    } else {
        1
    };
    crate::build_runtime(limit).block_on(run_parsed_auto(parsed));
}

async fn run_parsed_auto(parsed: AutoArgs) {
    let AutoArgs {
        targets,
        mut opts,
        out,
        stdin,
        secrets,
    } = parsed;
    if let Err(e) = validate_auto_opts(&opts) {
        eprintln!("error: {}", redact(&e, &secrets));
        std::process::exit(2);
    }

    let render_opts = opts.clone();
    opts.format = pipeline_format(&opts);

    let mut targets: Vec<(String, Option<Value>)> =
        targets.into_iter().map(|t| (t, None)).collect();
    if stdin && let Err(e) = read_stdin_targets(&mut targets) {
        eprintln!("error: {e}");
        std::process::exit(2);
    }
    if targets.is_empty() {
        eprintln!("error: no targets; pass <url|file> or use --stdin");
        std::process::exit(2);
    }

    let batch = stdin || targets.len() > 1;
    let ctx = match AutoContext::new(&opts) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {}", redact(&e, &secrets));
            std::process::exit(2);
        }
    };

    if !batch {
        let ctx = if opts.format != OutputFormat::Json && opts.fields.is_empty() {
            ctx.without_local_fingerprints()
        } else {
            ctx
        };
        opts.is_batch = false;
        let (target, meta) = targets.into_iter().next().expect("checked non-empty");
        let report = run_auto_one(&ctx, &target, meta, &opts).await;
        ctx.shutdown().await;
        finish_single(report, &render_opts, out, &secrets);
    }

    let submitted = targets.len();
    let file_writer = match out.as_deref() {
        Some(path) => match AtomicTempWriter::create(path) {
            Ok(w) => Some(w),
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        },
        None => None,
    };
    let flush_each = submitted <= 32;

    struct BatchSink {
        seen: usize,
        failed: usize,
        out_buf: Vec<u8>,
        file_writer: Option<AtomicTempWriter>,
        write_err: Option<String>,
        flush_each: bool,
    }

    let sink = std::sync::Arc::new(std::sync::Mutex::new(BatchSink {
        seen: 0,
        failed: 0,
        out_buf: Vec::with_capacity(2 * IO_BUF_CAPACITY),
        file_writer,
        write_err: None,
        flush_each,
    }));
    let fields = std::sync::Arc::new(opts.fields.clone());
    let sink_cb = std::sync::Arc::clone(&sink);
    let fields_cb = std::sync::Arc::clone(&fields);
    let secrets_cb = secrets.clone();

    thread_local! {
        static WORKER_LINE: std::cell::RefCell<Vec<u8>> =
            std::cell::RefCell::new(Vec::with_capacity(16 * 1024));
    }

    let result = run_auto_batch_parallel(&ctx, targets, &opts, move |report| {
        // Credentials echoed in error fields must never reach batch JSON lines.
        let mut report = report;
        redact_report(&mut report, &secrets_cb);
        // Format JSON on the producing worker core while `report.markdown` is cache-hot.
        WORKER_LINE.with(|cell| {
            let mut line = cell.borrow_mut();
            line.clear();
            append_report_line(&mut line, &report, &fields_cb);
            let ok = report.ok;
            let mut guard = sink_cb.lock().unwrap_or_else(|e| e.into_inner());
            if guard.write_err.is_some() {
                return;
            }
            guard.seen += 1;
            if !ok {
                guard.failed += 1;
            }
            if let Some(fw) = guard.file_writer.as_mut() {
                if let Err(e) = fw.write_all(&line) {
                    guard.write_err = Some(e);
                }
            } else {
                guard.out_buf.extend_from_slice(&line);
                if guard.flush_each || guard.out_buf.len() >= IO_BUF_CAPACITY {
                    let mut stdout = std::io::stdout().lock();
                    let mut res = stdout.write_all(&guard.out_buf);
                    if guard.flush_each {
                        res = res.and_then(|()| stdout.flush());
                    }
                    if let Err(e) = res {
                        guard.write_err = Some(format!("stdout: {e}"));
                    }
                    guard.out_buf.clear();
                }
            }
        });
    })
    .await;

    let (seen, failed, file_writer, mut write_err) = {
        let mut guard = sink.lock().unwrap_or_else(|e| e.into_inner());
        if guard.file_writer.is_none() && guard.write_err.is_none() {
            let mut stdout = std::io::stdout().lock();
            if let Err(e) = stdout
                .write_all(&guard.out_buf)
                .and_then(|()| stdout.flush())
            {
                guard.write_err = Some(format!("stdout: {e}"));
            }
            guard.out_buf.clear();
        }
        (
            guard.seen,
            guard.failed,
            guard.file_writer.take(),
            guard.write_err.take(),
        )
    };
    if let Err(e) = result {
        drop(file_writer);
        eprintln!("error: {}", redact(&e, &secrets));
        std::process::exit(2);
    }
    ctx.shutdown().await;

    if let Some(e) = write_err.take() {
        drop(file_writer);
        eprintln!("error: {e}");
        std::process::exit(1);
    }

    if let (Some(out_path), Some(fw)) = (out, file_writer) {
        let bytes = match fw.commit() {
            Ok(n) => n,
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        };
        let receipt = json!({
            "ok": failed == 0,
            "out": out_path.display().to_string(),
            "bytes": bytes,
            "total": submitted,
            "failed": failed,
            "skipped": submitted - seen,
        });
        println!("{}", json_line(&receipt));
    }
    if failed > 0 {
        std::process::exit(1);
    }
}

/// Renders the single-target result; exits the process on every path.
fn finish_single(
    mut report: AutoReport,
    opts: &AutoOpts,
    out: Option<PathBuf>,
    secrets: &[String],
) -> ! {
    redact_report(&mut report, secrets);
    let json_like = opts.format == OutputFormat::Json || !opts.fields.is_empty();
    let exit = report.exit_code();
    let kind = fail_kind_name(report.error_kind);
    let message = report
        .error_message
        .clone()
        .unwrap_or_else(|| "extraction failed".to_string());

    if let Some(out_path) = out {
        if report.ok {
            let content = render_report_text(&report, opts);
            let bytes = match write_atomic(&out_path, content.as_bytes()) {
                Ok(n) => n,
                Err(e) => {
                    eprintln!("error: {e}");
                    std::process::exit(1);
                }
            };
            let receipt = json!({
                "ok": true,
                "url": report.url,
                "out": out_path.display().to_string(),
                "bytes": bytes,
                "truncated": report.truncated,
                "title": report.title,
            });
            println!("{}", json_line(&receipt));
            std::process::exit(0);
        }
        let receipt = json!({
            "ok": false,
            "url": report.url,
            "out": out_path.display().to_string(),
            "bytes": 0,
            "error_kind": kind,
            "error": message,
        });
        println!("{}", json_line(&receipt));
        std::process::exit(exit);
    }

    if !report.ok {
        if json_like {
            println!("{}", json_line(&report.to_json_value(&opts.fields)));
        } else {
            eprintln!("error [{kind}]: {message}");
        }
        std::process::exit(exit);
    }

    if json_like {
        println!("{}", json_line(&report.to_json_value(&opts.fields)));
    } else {
        print!("{}", render_report_text(&report, opts));
    }
    std::process::exit(0);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MapFormat {
    Md,
    Json,
    Text,
}

fn parse_map_format(raw: &str) -> Result<MapFormat, String> {
    match raw.to_ascii_lowercase().as_str() {
        "md" | "markdown" => Ok(MapFormat::Md),
        "json" => Ok(MapFormat::Json),
        "text" => Ok(MapFormat::Text),
        _ => Err("--format expects md, json, or text".into()),
    }
}

pub async fn run_map(args: &[String]) {
    let mut url: Option<String> = None;
    let mut limit = DEFAULT_MAP_LIMIT;
    let mut format = MapFormat::Md;
    let mut timeout_ms: Option<u64> = None;
    let mut proxy: Option<String> = None;
    let mut allow_private = false;

    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].clone();
        let (name, inline) = match arg.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n.to_string(), Some(v.to_string())),
            _ => (arg.clone(), None),
        };
        let take_value = |flag: &str, i: &mut usize| -> Result<String, String> {
            if let Some(v) = inline.clone() {
                return Ok(v);
            }
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| format!("{flag} requires a value"))
        };
        let mut i_next = i;
        let res: Result<(), String> = (|| {
            match name.as_str() {
                "-h" | "--help" => {
                    eprintln!(
                        "usage: rustcrawl map <url> [--limit N] [--format md|json|text] \
                         [--timeout-ms N] [--proxy URL] [--public-only] [--allow-private]"
                    );
                    std::process::exit(0);
                }
                "--json" => format = MapFormat::Json,
                "--md" => format = MapFormat::Md,
                "--text" => format = MapFormat::Text,
                "--public-only" => {}
                "--limit" => {
                    let v = take_value("--limit", &mut i_next)?;
                    limit = v
                        .parse()
                        .map_err(|_| "--limit requires an integer".to_string())?;
                }
                "--format" => {
                    let v = take_value("--format", &mut i_next)?;
                    format = parse_map_format(&v)?;
                }
                "--timeout-ms" => {
                    let v = take_value("--timeout-ms", &mut i_next)?;
                    timeout_ms = Some(
                        v.parse()
                            .map_err(|_| "--timeout-ms requires an integer".to_string())?,
                    );
                }
                "--proxy" => proxy = Some(take_value("--proxy", &mut i_next)?),
                "--allow-private" => allow_private = true,
                other if !other.starts_with('-') => url = Some(arg.clone()),
                other => return Err(format!("unknown option: {other}")),
            }
            Ok(())
        })();
        if let Err(e) = res {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
        i = i_next + 1;
    }

    let Some(url) = url else {
        eprintln!("error: map requires a <url>");
        std::process::exit(2);
    };
    let mut config = FetchConfig {
        allow_private_for_tests: allow_private,
        ..Default::default()
    };
    if let Some(ms) = timeout_ms {
        config.timeout = Duration::from_millis(ms.clamp(500, 120_000));
    }
    config.proxy = proxy
        .or_else(|| std::env::var("RUSTCRAWL_PROXY").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let client = match FetchClient::new(config) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };
    let opts = DiscoverOpts {
        limit,
        ..Default::default()
    };
    match discover_site(&client, &url, &opts).await {
        Ok(report) => {
            let stdout = std::io::stdout();
            let mut writer = BufWriter::with_capacity(IO_BUF_CAPACITY, stdout.lock());
            let write_res = match format {
                MapFormat::Json => {
                    let payload = json!({
                        "ok": true,
                        "url": report.seed,
                        "count": report.urls.len(),
                        "truncated": report.truncated,
                        "urls": report.urls,
                    });
                    writeln!(writer, "{}", json_line(&payload))
                }
                MapFormat::Md => report
                    .urls
                    .iter()
                    .try_for_each(|u| writeln!(writer, "- {}", u.url)),
                MapFormat::Text => report
                    .urls
                    .iter()
                    .try_for_each(|u| writeln!(writer, "{}", u.url)),
            }
            .and_then(|()| writer.flush());
            if let Err(e) = write_res {
                eprintln!("error: stdout: {e}");
                std::process::exit(1);
            }
        }
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    }
}

pub async fn run_daemon(args: &[String]) {
    match args.first().map(String::as_str) {
        Some("status") => match daemon::daemon_status().await {
            Some(s) => {
                let payload = json!({
                    "running": true,
                    "pid": s.pid,
                    "uptime_ms": s.uptime_ms,
                    "fetching": s.fetching,
                    "served": s.served,
                    "recycled": s.recycled,
                    "pss_bytes": s.pss_bytes,
                });
                println!("{}", json_line(&payload));
            }
            None => {
                let payload = json!({
                    "running": false,
                    "pid": null,
                    "uptime_ms": null,
                    "fetching": null,
                    "served": null,
                    "recycled": null,
                    "pss_bytes": null,
                });
                println!("{}", json_line(&payload));
                std::process::exit(1);
            }
        },
        Some("stop") => {
            if let Err(e) = daemon::daemon_stop().await {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        }
        _ => {
            eprintln!("usage: rustcrawl daemon <status|stop>");
            std::process::exit(2);
        }
    }
}

/// Entry point for the daemon worker process; never returns.
pub async fn run_worker(args: &[String]) -> ! {
    let socket = args
        .get(1)
        .map(PathBuf::from)
        .unwrap_or_else(daemon::default_socket_path);
    match daemon::run_daemon_worker(socket).await {
        Ok(()) => std::process::exit(0),
        Err(e) => {
            eprintln!("daemon worker error: {e}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rc_engine::slice::format_outline;

    #[test]
    fn batch_lines_match_report_schema() {
        let mut buf = Vec::new();
        let long_body = format!(
            "{}\"quoted\"\\slash\t\n\r\x08\x0c\x00\x1f日本語🚀{}",
            "a".repeat(256),
            "b".repeat(129)
        );
        for report in [
            AutoReport::default(),
            AutoReport {
                ok: true,
                url: "https://example.com/a?x=1".into(),
                final_url: Some("https://example.com/b".into()),
                source: Some("http".into()),
                tier: Some("http".into()),
                status: Some(200),
                elapsed_ms: 42,
                title: "Title \"1\" \\ <tag>".into(),
                markdown: long_body.clone(),
                text: Some(long_body),
                html: Some("<p>hi</p>".into()),
                negotiated_markdown: true,
                truncated: true,
                query_matched: Some(true),
                attempts: vec![rc_engine::judge::AttemptRecord {
                    tier: "http".into(),
                    identity: Some("chrome".into()),
                    status: 200,
                    elapsed_ms: 10,
                    outcome: "ok".into(),
                    error_kind: FailKind::None,
                    waf_vendor: None,
                }],
                error_kind: FailKind::Thin,
                error_message: Some("thin\nbody".into()),
                waf_vendor: Some("cloudflare".into()),
                description: Some("desc".into()),
                author: Some("author".into()),
                published_at: Some("2026-01-01".into()),
                modified_at: Some("2026-01-02".into()),
                canonical_url: Some("https://example.com/b".into()),
                language: Some("ja".into()),
                site_name: Some("Example".into()),
                page_type: Some("article".into()),
                links_count: Some(2),
                links: Some(vec!["https://a.test".into(), "https://b.test/\"q\"".into()]),
                tables: Some(vec![rc_engine::slice::ExtractedTable {
                    heading: Some("Pricing".into()),
                    headers: vec!["h".into()],
                    rows: vec![vec!["v".into()]],
                    records: vec![],
                    markdown: "| h |\n| --- |\n| v |".into(),
                    tsv: "h\nv".into(),
                }]),
                outline: Some(vec![rc_engine::slice::HeadingEntry {
                    index: 1,
                    level: 1,
                    title: "Intro".into(),
                    slug: "intro".into(),
                    char_count: 12,
                    byte_start: 0,
                    byte_end: 12,
                }]),
                retryable: true,
                body_excerpt: Some("excerpt".into()),
                archived_at: Some("20260101".into()),
                archive_url: Some("https://web.archive.org/x".into()),
                search: Some(json!({"rank": 2, "tags": ["news"]})),
                xxh64: Some("0123456789abcdef".into()),
                simhash64: Some("fedcba9876543210".into()),
                parse_us: Some(321),
            },
        ] {
            for fields in [vec![], vec!["markdown".to_string()]] {
                let start = buf.len();
                append_report_line(&mut buf, &report, &fields);
                let line = &buf[start..];
                assert_eq!(line.last(), Some(&b'\n'));
                assert_eq!(line.iter().filter(|&&b| b == b'\n').count(), 1);
                assert_eq!(
                    serde_json::from_slice::<Value>(line).unwrap(),
                    report.to_json_value(&fields)
                );
            }
        }
    }

    #[test]
    fn hand_written_fragments_match_serde() {
        let kinds = [
            FailKind::None,
            FailKind::InvalidUrl,
            FailKind::NotFound,
            FailKind::NetworkError,
            FailKind::Timeout,
            FailKind::RateLimited,
            FailKind::Blocked,
            FailKind::LoginRequired,
            FailKind::Thin,
            FailKind::Empty,
            FailKind::UnsupportedType,
            FailKind::SelectNoMatch,
            FailKind::SectionNoMatch,
            FailKind::TablesNoMatch,
        ];
        let attempts: Vec<AttemptRecord> = kinds
            .into_iter()
            .map(|kind| {
                assert_eq!(fail_kind_json(kind), serde_json::to_vec(&kind).unwrap());
                AttemptRecord {
                    tier: "h\"ttp\u{1}".into(),
                    identity: (kind == FailKind::None).then(|| "chrome".into()),
                    status: u16::MAX,
                    elapsed_ms: u64::MAX,
                    outcome: "日本\n".repeat(20),
                    error_kind: kind,
                    waf_vendor: (kind == FailKind::Blocked).then(|| "akamai".into()),
                }
            })
            .collect();
        for len in [0, 1, attempts.len()] {
            let mut out = Vec::new();
            write_attempts(&mut out, &attempts[..len], rc_native::native_active());
            assert_eq!(out, serde_json::to_vec(&attempts[..len]).unwrap());
        }
    }

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn view_flags_conflict() {
        assert!(parse_auto(&argv(&["--outline", "--tables", "u"])).is_err());
        assert!(parse_auto(&argv(&["--outline", "--section", "s", "u"])).is_err());
        assert!(parse_auto(&argv(&["--query", "q", "--select", "a", "u"])).is_err());
        let ok = parse_auto(&argv(&["--outline", "u"])).unwrap();
        assert_eq!(ok.opts.view, SliceView::Outline);
        // Repeating the same view flag is allowed.
        assert!(parse_auto(&argv(&["--outline", "--outline", "u"])).is_ok());
    }

    #[test]
    fn format_flags_conflict() {
        assert!(parse_auto(&argv(&["--md", "--json", "u"])).is_err());
        assert!(parse_auto(&argv(&["--json", "--format", "text", "u"])).is_err());
        assert!(parse_auto(&argv(&["--format=html", "--md", "u"])).is_err());
        assert_eq!(
            parse_auto(&argv(&["--format=html", "u"]))
                .unwrap()
                .opts
                .format,
            OutputFormat::Html
        );
        assert_eq!(
            parse_auto(&argv(&["--text", "u"])).unwrap().opts.format,
            OutputFormat::Text
        );
    }

    #[test]
    fn unknown_flags_rejected() {
        assert!(parse_auto(&argv(&["--nope", "u"])).is_err());
        // Unknown flags never echo an inline value.
        let err = parse_auto(&argv(&["--secret-token=abc", "u"])).unwrap_err();
        assert!(!err.contains("abc"));
    }

    #[test]
    fn fields_imply_json_format() {
        let parsed = parse_auto(&argv(&["--fields", "url,title", "u"])).unwrap();
        assert_eq!(parsed.opts.format, OutputFormat::Json);
        assert_eq!(
            parsed.opts.fields,
            vec!["url".to_string(), "title".to_string()]
        );
        let parsed = parse_auto(&argv(&["--md", "--fields", "url", "u"])).unwrap();
        assert_eq!(parsed.opts.format, OutputFormat::Md);
    }

    #[test]
    fn cache_policy_mapping() {
        assert_eq!(
            parse_auto(&argv(&["u"])).unwrap().opts.cache_policy,
            CachePolicy::Default
        );
        assert_eq!(
            parse_auto(&argv(&["--max-age-hours", "5", "u"]))
                .unwrap()
                .opts
                .cache_policy,
            CachePolicy::MaxAgeHours(5)
        );
        assert_eq!(
            parse_auto(&argv(&["--max-age-hours", "0", "u"]))
                .unwrap()
                .opts
                .cache_policy,
            CachePolicy::Refresh
        );
        assert_eq!(
            parse_auto(&argv(&["--max-age-hours=-1", "u"]))
                .unwrap()
                .opts
                .cache_policy,
            CachePolicy::CacheOnly
        );
        assert!(parse_auto(&argv(&["--max-age-hours", "-2", "u"])).is_err());
        assert_eq!(
            parse_auto(&argv(&["--no-cache", "u"]))
                .unwrap()
                .opts
                .cache_policy,
            CachePolicy::Disabled
        );
    }

    #[test]
    fn concurrency_bounds() {
        assert!(parse_auto(&argv(&["--concurrency", "0", "u"])).is_err());
        assert!(parse_auto(&argv(&["--concurrency", "17", "u"])).is_err());
        assert_eq!(
            parse_auto(&argv(&["--concurrency", "16", "u"]))
                .unwrap()
                .opts
                .concurrency,
            16
        );
    }

    #[test]
    fn header_and_secret_redaction() {
        let parsed = parse_auto(&argv(&["--header", "X-Secret: hunter2", "u"])).unwrap();
        assert_eq!(
            parsed.opts.headers,
            vec![("X-Secret".to_string(), "hunter2".to_string())]
        );
        let msg = redact("header `X-Secret: hunter2` rejected", &parsed.secrets);
        assert!(!msg.contains("hunter2"));
        assert!(msg.contains("[redacted]"));
        assert!(parse_auto(&argv(&["--header", "nocolon", "u"])).is_err());
    }

    #[test]
    fn data_at_file_implies_post() {
        let dir = std::env::temp_dir().join(format!("rc-auto-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let data = dir.join("body.json");
        std::fs::write(&data, "{\"a\":1}").unwrap();
        let parsed = parse_auto(&argv(&["--data", &format!("@{}", data.display()), "u"])).unwrap();
        assert_eq!(parsed.opts.data.as_deref(), Some("{\"a\":1}"));
        assert_eq!(parsed.opts.method, "POST");
        assert!(parse_auto(&argv(&["--data", "@/nonexistent-rc", "u"])).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn exit_codes_cover_zero_through_six() {
        let mut report = AutoReport::default();
        assert_eq!(report.exit_code(), 0);
        for (kind, code) in [
            (FailKind::NotFound, 1),
            (FailKind::UnsupportedType, 1),
            (FailKind::InvalidUrl, 2),
            (FailKind::NetworkError, 3),
            (FailKind::Timeout, 3),
            (FailKind::RateLimited, 3),
            (FailKind::Blocked, 4),
            (FailKind::LoginRequired, 5),
            (FailKind::Thin, 6),
            (FailKind::Empty, 6),
            (FailKind::SelectNoMatch, 6),
            (FailKind::SectionNoMatch, 6),
            (FailKind::TablesNoMatch, 6),
        ] {
            report.error_kind = kind;
            assert_eq!(report.exit_code(), code, "{kind:?}");
        }
    }

    #[test]
    fn stdin_line_parsing() {
        assert_eq!(parse_stdin_target("").unwrap(), None);
        assert_eq!(parse_stdin_target("# comment").unwrap(), None);
        assert_eq!(
            parse_stdin_target("https://example.com").unwrap(),
            Some(("https://example.com".to_string(), None))
        );
        let (url, meta) = parse_stdin_target("{\"url\":\"https://example.com\",\"q\":\"x\"}")
            .unwrap()
            .unwrap();
        assert_eq!(url, "https://example.com");
        let meta = meta.unwrap();
        assert_eq!(meta.get("q").and_then(Value::as_str), Some("x"));
        assert!(parse_stdin_target("{\"nourl\":1}").is_err());
        assert!(parse_stdin_target("{bad json").is_err());
    }

    #[test]
    fn write_atomic_replaces_file() {
        let dir = std::env::temp_dir().join(format!("rc-auto-out-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("result.md");
        let n = write_atomic(&path, b"hello").unwrap();
        assert_eq!(n, 5);
        assert_eq!(std::fs::read(&path).unwrap(), b"hello");
        std::fs::remove_dir_all(&dir).ok();
    }

    fn temp_html(name: &str) -> String {
        let dir = std::env::temp_dir().join(format!("rc-auto-html-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        let mut f = std::fs::File::create(&path).unwrap();
        write!(
            f,
            "<html><head><title>T</title></head><body><main>\
             <h1>Top</h1><p>alpha beta</p>\
             <h2>Results</h2><p>gamma delta</p>\
             <table><tr><th>A</th><th>B</th></tr><tr><td>1</td><td>2</td></tr></table>\
             <a href=\"/x\">x</a></main></body></html>"
        )
        .unwrap();
        path.display().to_string()
    }

    fn base_opts(view: SliceView) -> AutoOpts {
        AutoOpts {
            view,
            // Disabled keeps tests off the on-disk cache.
            cache_policy: CachePolicy::Disabled,
            ..AutoOpts::default()
        }
    }

    async fn run_local(target: &str, opts: &AutoOpts) -> AutoReport {
        let ctx = AutoContext::new(opts).unwrap();
        let report = run_auto_one(&ctx, target, None, opts).await;
        ctx.shutdown().await;
        report
    }

    #[tokio::test]
    async fn local_file_extraction_and_views() {
        let path = temp_html("page.html");

        let plain = run_local(&path, &base_opts(SliceView::None)).await;
        assert!(plain.ok, "{:?}", plain.error_message);
        assert!(plain.markdown.contains("alpha beta"));

        let outline = run_local(&path, &base_opts(SliceView::Outline)).await;
        assert!(outline.ok);
        assert!(outline.outline.is_some());
        let formatted = format_outline(outline.outline.as_ref().unwrap());
        assert!(formatted.contains("Results"));
        assert!(outline.markdown.contains("Results"));

        let section = run_local(&path, &base_opts(SliceView::Section("Results".into()))).await;
        assert!(section.ok, "{:?}", section.error_message);
        assert!(section.markdown.contains("gamma delta"));
        assert!(!section.markdown.contains("alpha beta"));

        let query = run_local(
            &path,
            &AutoOpts {
                max_chars: Some(400),
                ..base_opts(SliceView::Query("gamma".into()))
            },
        )
        .await;
        assert!(query.ok);
        assert!(query.markdown.contains("gamma"));

        let tables = run_local(&path, &base_opts(SliceView::Tables)).await;
        assert!(tables.ok, "{:?}", tables.error_message);
        assert_eq!(tables.tables.as_ref().unwrap().len(), 1);
        let text_table_opts = AutoOpts {
            format: OutputFormat::Text,
            ..base_opts(SliceView::Tables)
        };
        let tsv = render_report_text(&tables, &text_table_opts);
        assert!(tsv.contains("A\tB"));
        assert!(tsv.contains("1\t2"));

        let select = run_local(&path, &base_opts(SliceView::Select("h2".into()))).await;
        assert!(select.ok, "{:?}", select.error_message);
        assert!(select.markdown.contains("Results"));

        let wrapped = run_local(
            &path,
            &AutoOpts {
                wrap_untrusted: true,
                ..base_opts(SliceView::None)
            },
        )
        .await;
        assert!(wrapped.ok);
        assert!(wrapped.markdown.starts_with("<<<UNTRUSTED id="));

        let out_path =
            std::env::temp_dir().join(format!("rc-auto-receipt-{}.md", std::process::id()));
        let report = run_local(&path, &base_opts(SliceView::None)).await;
        let content = render_report_text(&report, &base_opts(SliceView::None));
        let bytes = write_atomic(&out_path, content.as_bytes()).unwrap();
        assert!(bytes > 0);
        std::fs::remove_file(&out_path).ok();
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_replaces_a_symlink_without_touching_its_target() {
        let dir = std::env::temp_dir().join(format!("rc-auto-write-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let secret = dir.join("secret.txt");
        std::fs::write(&secret, b"keep").unwrap();
        let link = dir.join("report.md");
        std::os::unix::fs::symlink(&secret, &link).unwrap();

        assert_eq!(write_atomic(&link, b"fresh").unwrap(), 5);
        assert_eq!(
            std::fs::read(&secret).unwrap(),
            b"keep",
            "the symlink target must stay untouched"
        );
        assert!(
            !std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link itself is replaced"
        );
        assert_eq!(std::fs::read(&link).unwrap(), b"fresh");

        write_atomic(&link, b"again").unwrap();
        assert_eq!(std::fs::read(&link).unwrap(), b"again");
        let leftover: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            leftover.is_empty(),
            "no temp files may survive: {leftover:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pipeline_format_downgrades_text_for_markdown_views() {
        let f = |view, format| {
            pipeline_format(&AutoOpts {
                view,
                format,
                ..AutoOpts::default()
            })
        };
        assert_eq!(f(SliceView::Outline, OutputFormat::Text), OutputFormat::Md);
        assert_eq!(
            f(SliceView::Section("s".into()), OutputFormat::Text),
            OutputFormat::Md
        );
        assert_eq!(f(SliceView::Tables, OutputFormat::Text), OutputFormat::Md);
        assert_eq!(f(SliceView::None, OutputFormat::Text), OutputFormat::Text);
        assert_eq!(
            f(SliceView::Query("q".into()), OutputFormat::Text),
            OutputFormat::Text
        );
        assert_eq!(
            f(SliceView::Select("a".into()), OutputFormat::Text),
            OutputFormat::Text
        );
        assert_eq!(f(SliceView::Links, OutputFormat::Text), OutputFormat::Text);
        assert_eq!(f(SliceView::Outline, OutputFormat::Md), OutputFormat::Md);
    }

    #[test]
    fn report_json_respects_fields() {
        let mut report = AutoReport {
            ok: true,
            url: "https://example.com".into(),
            title: "T".into(),
            markdown: "body".into(),
            ..AutoReport::default()
        };
        report.error_kind = FailKind::None;
        let val = report.to_json_value(&["url".to_string(), "title".to_string()]);
        let obj = val.as_object().unwrap();
        assert!(obj.contains_key("url"));
        assert!(obj.contains_key("title"));
        assert!(!obj.contains_key("markdown"));
        assert!(obj.contains_key("ok"));
    }

    #[test]
    fn render_report_text_borrows_without_cloning() {
        let report = AutoReport {
            markdown: "hello".into(),
            text: Some("plain".into()),
            html: Some("<p>hi</p>".into()),
            ..Default::default()
        };
        let md = render_report_text(&report, &AutoOpts::default());
        assert!(matches!(md, Cow::Borrowed("hello")));
        let txt = render_report_text(
            &report,
            &AutoOpts {
                format: OutputFormat::Text,
                ..AutoOpts::default()
            },
        );
        assert!(matches!(txt, Cow::Borrowed("plain")));
        let html = render_report_text(
            &report,
            &AutoOpts {
                format: OutputFormat::Html,
                ..AutoOpts::default()
            },
        );
        assert!(matches!(html, Cow::Borrowed("<p>hi</p>")));
    }

    #[test]
    fn stdin_line_reader_rejects_oversized_line() {
        let mut big = "https://example.com/".to_string();
        big.extend(std::iter::repeat_n('a', MAX_STDIN_LINE_BYTES));
        big.push('\n');
        let mut out = Vec::new();
        let err = read_stdin_targets_from(big.as_bytes(), &mut out).unwrap_err();
        assert!(err.contains("16 MiB"), "{err}");
    }

    #[test]
    fn stdin_target_count_is_capped() {
        let mut out = Vec::new();
        let input = "https://example.com/\n".repeat(MAX_STDIN_TARGETS);
        read_stdin_targets_from(input.as_bytes(), &mut out).unwrap();
        assert_eq!(out.len(), MAX_STDIN_TARGETS);

        let mut out = Vec::new();
        let input = "https://example.com/\n".repeat(MAX_STDIN_TARGETS + 1);
        let err = read_stdin_targets_from(input.as_bytes(), &mut out).unwrap_err();
        assert!(err.contains("target count"), "{err}");
        assert!(out.len() <= MAX_STDIN_TARGETS);
    }

    #[test]
    fn batch_and_single_json_output_redact_secrets() {
        let secret = "socks5://user:hunter2@127.0.0.1:9050".to_string();
        let mut report = AutoReport {
            ok: false,
            url: "https://example.com".into(),
            error_kind: FailKind::NetworkError,
            error_message: Some(format!("proxy {secret} refused")),
            body_excerpt: Some(format!("retry via {secret} failed")),
            ..AutoReport::default()
        };
        redact_report(&mut report, std::slice::from_ref(&secret));

        let mut buf = Vec::new();
        append_report_line(&mut buf, &report, &[]);
        let line = String::from_utf8(buf).unwrap();
        assert!(!line.contains("hunter2"), "{line}");
        let val: Value = serde_json::from_str(line.trim_end()).unwrap();
        assert_eq!(val["error_message"], "proxy [redacted] refused");
        assert_eq!(val["body_excerpt"], "retry via [redacted] failed");

        // Field-filtered JSON output is redacted too.
        let mut buf = Vec::new();
        append_report_line(&mut buf, &report, &["error_message".to_string()]);
        let line = String::from_utf8(buf).unwrap();
        assert!(!line.contains("hunter2"), "{line}");
        assert!(line.contains("[redacted]"), "{line}");
    }

    #[test]
    fn atomic_temp_writer_streams_and_cleans_up_on_drop() {
        let dir = std::env::temp_dir().join(format!("rc-auto-stream-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("batch.ndjson");
        let mut w = AtomicTempWriter::create(&target).unwrap();
        let temp_path = w.temp.clone();
        w.write_all(b"{\"ok\":true}\n").unwrap();
        drop(w);
        assert!(!target.exists());
        assert!(!temp_path.exists());

        let mut w = AtomicTempWriter::create(&target).unwrap();
        w.write_all(b"{\"ok\":true}\n").unwrap();
        assert_eq!(w.commit().unwrap(), 12);
        assert_eq!(std::fs::read(&target).unwrap(), b"{\"ok\":true}\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_map_format_validates_values() {
        assert_eq!(parse_map_format("md").unwrap(), MapFormat::Md);
        assert_eq!(parse_map_format("markdown").unwrap(), MapFormat::Md);
        assert_eq!(parse_map_format("json").unwrap(), MapFormat::Json);
        assert_eq!(parse_map_format("text").unwrap(), MapFormat::Text);
        assert!(parse_map_format("xml").is_err());
    }
}
