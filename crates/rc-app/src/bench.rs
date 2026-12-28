//! Synthetic micro-benchmarks for RustCrawl kernels and extraction pipelines.

use std::hint::black_box;
use std::io::{self, Write};
use std::time::Instant;

use rc_engine::doc::{ExtractMode, ParseOpts, parse_html_document};
use serde::Serialize;

const DEFAULT_TRIALS: usize = 5;
const WARMUP_ITERS: usize = 8;

struct BenchConfig {
    json: bool,
    trials: usize,
}

#[derive(Debug, Clone, Serialize)]
struct CapsSnapshot {
    compiled_native: bool,
    avx2_fma: bool,
    popcnt: bool,
    bmi1: bool,
    bmi2: bool,
}

#[derive(Debug, Clone, Serialize)]
struct BenchResult {
    name: String,
    group: &'static str,
    bytes: usize,
    iters: usize,
    us_samples: Vec<f64>,
    gb_s_samples: Vec<f64>,
    median_us: f64,
    iqr_us: f64,
    median_gb_s: f64,
    interleaved_order: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pages_per_s: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
struct BenchReport {
    version: &'static str,
    arch: &'static str,
    native_active: bool,
    caps: CapsSnapshot,
    synthetic_input_bytes: usize,
    trials: usize,
    interleaved_order: bool,
    benchmarks: Vec<BenchResult>,
}

fn active_backend_label(native_active: bool) -> &'static str {
    if !native_active {
        "dispatch (fallback)"
    } else if cfg!(target_arch = "x86_64") {
        "native (AVX2)"
    } else {
        "native (portable)"
    }
}

fn hash_backend_label(native_active: bool) -> &'static str {
    if !native_active {
        "dispatch (fallback)"
    } else if cfg!(target_arch = "x86_64") {
        "native (x86_64)"
    } else {
        "native (portable)"
    }
}

fn fma_backend_label(native_active: bool) -> &'static str {
    if !native_active {
        "dispatch (fallback)"
    } else if cfg!(target_arch = "x86_64") {
        "native (AVX2+FMA)"
    } else {
        "native (portable)"
    }
}

fn pipeline_backend_label(native_active: bool) -> &'static str {
    if !native_active {
        "dispatch (fallback)"
    } else if cfg!(target_arch = "x86_64") {
        "native (C11)"
    } else {
        "native (portable)"
    }
}

fn parse_trials(raw: &str) -> Result<usize, String> {
    let n: usize = raw
        .parse()
        .map_err(|_| format!("invalid --trials value: {raw}"))?;
    if n == 0 {
        return Err("--trials must be >= 1".to_string());
    }
    Ok(n)
}

fn parse_args(args: impl IntoIterator<Item = String>) -> Result<BenchConfig, String> {
    let mut json = false;
    let mut trials = DEFAULT_TRIALS;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--json" => json = true,
            "--trials" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| "--trials requires a positive integer".to_string())?;
                trials = parse_trials(&raw)?;
            }
            other => {
                if let Some(raw) = other.strip_prefix("--trials=") {
                    trials = parse_trials(raw)?;
                } else {
                    return Err(format!("unknown bench flag: {other}"));
                }
            }
        }
    }
    Ok(BenchConfig { json, trials })
}

fn sample_html(target_bytes: usize) -> String {
    let block = concat!(
        "<article><h2>RustCrawl Zero-DOM Engine — 日本語ベンチ</h2>",
        "<p>Single-pass <strong>C11</strong> + <em>AVX2 ASM</em> parsing with ",
        "<a href=\"https://example.com/guide?utm_source=bench\">zero html5ever DOM</a> ",
        "for blazing throughput &amp; clean Markdown &mdash; no V8 GC.</p>",
        "<script type=\"application/ld+json\">{\"@type\":\"Article\",\"name\":\"ZeroDOM\"}</script>",
        "<pre><code class=\"language-rust\">fn main() {\n    println!(\"hi\");\n}</code></pre>",
        "<table><tr><th>A</th><th>B</th></tr><tr><td>1</td><td>2</td></tr></table>",
        "</article>\n"
    );
    let mut s = String::with_capacity(target_bytes + 512);
    s.push_str("<!DOCTYPE html><html lang=\"ja\"><head><title>Bench</title></head><body><main>");
    while s.len() < target_bytes {
        s.push_str(block);
    }
    s.push_str("</main></body></html>");
    s
}

fn percentile_sorted(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let idx = p * (sorted.len() - 1) as f64;
    let lo = idx.floor() as usize;
    let hi = idx.ceil() as usize;
    let frac = idx - lo as f64;
    sorted[lo] + (sorted[hi] - sorted[lo]) * frac
}

#[allow(clippy::too_many_arguments)]
fn summarize_samples(
    name: String,
    group: &'static str,
    bytes: usize,
    iters: usize,
    us_samples: Vec<f64>,
    gb_s_samples: Vec<f64>,
    interleaved_order: bool,
    include_pages_per_s: bool,
) -> BenchResult {
    let mut us_sorted = us_samples.clone();
    let mut gb_sorted = gb_s_samples.clone();
    us_sorted.sort_by(f64::total_cmp);
    gb_sorted.sort_by(f64::total_cmp);
    let median_us = percentile_sorted(&us_sorted, 0.5);
    let q1_us = percentile_sorted(&us_sorted, 0.25);
    let q3_us = percentile_sorted(&us_sorted, 0.75);
    let median_gb_s = percentile_sorted(&gb_sorted, 0.5);
    let pages_per_s = if include_pages_per_s && median_us > 0.0 {
        Some(1e6 / median_us)
    } else {
        None
    };
    BenchResult {
        name,
        group,
        bytes,
        iters,
        us_samples,
        gb_s_samples,
        median_us,
        iqr_us: q3_us - q1_us,
        median_gb_s,
        interleaved_order,
        pages_per_s,
    }
}

fn time_once(bytes: usize, iters: usize, mut f: impl FnMut()) -> (f64, f64) {
    let t0 = Instant::now();
    for _ in 0..iters {
        f();
    }
    let dt = t0.elapsed().as_secs_f64();
    let gb_s = if dt > 0.0 {
        (bytes * iters) as f64 / dt / 1e9
    } else {
        0.0
    };
    let us = dt / iters as f64 * 1e6;
    (us, gb_s)
}

struct TrialSamples {
    us: Vec<f64>,
    gb_s: Vec<f64>,
}

// Scalar baselines mirroring rc-native's portable fallback kernel semantics.
fn scalar_scan_marks(bytes: &[u8]) -> u32 {
    let mut marks = 0;
    let mut dollar = false;
    for &b in bytes {
        marks |= u32::from(b >= 128)
            | (u32::from(b == 0) << 1)
            | (u32::from(b == 13) << 2)
            | (u32::from(dollar && b == b'R') << 3)
            | (u32::from(b == 27) << 4);
        dollar = b == b'$';
    }
    marks
}

fn scalar_weigh_utf8(bytes: &[u8]) -> (usize, usize) {
    let (mut weight, mut chars) = (0, 0);
    for (i, &b) in bytes.iter().enumerate() {
        weight += usize::from(b > 32) + usize::from(b >= 192) + usize::from(b >= 227);
        chars += usize::from((33..128).contains(&b) || b >= 192);
        if b == 227 && bytes[i..].starts_with(b"\xe3\x80\x80") {
            weight -= 2;
        }
    }
    (weight, chars)
}

fn scalar_word_count(bytes: &[u8]) -> usize {
    let (mut words, mut wide, mut prev) = (0, 0, false);
    for &b in bytes {
        let letter = b.is_ascii_alphanumeric() || b >= 128;
        words += usize::from(letter && !prev && b < 227);
        wide += usize::from(b >= 227);
        prev = letter;
    }
    words + wide / 2
}

fn measure_pair(
    bytes: usize,
    iters_a: usize,
    iters_b: usize,
    trials: usize,
    mut a: impl FnMut(),
    mut b: impl FnMut(),
) -> (TrialSamples, TrialSamples) {
    for _ in 0..WARMUP_ITERS {
        a();
        b();
    }
    let mut a_us = Vec::with_capacity(trials);
    let mut a_gb = Vec::with_capacity(trials);
    let mut b_us = Vec::with_capacity(trials);
    let mut b_gb = Vec::with_capacity(trials);
    for t in 0..trials {
        // Alternate AB/BA order across trials to cancel warm-up and turbo bias.
        if t % 2 == 0 {
            let (u, g) = time_once(bytes, iters_a, &mut a);
            a_us.push(u);
            a_gb.push(g);
            let (u, g) = time_once(bytes, iters_b, &mut b);
            b_us.push(u);
            b_gb.push(g);
        } else {
            let (u, g) = time_once(bytes, iters_b, &mut b);
            b_us.push(u);
            b_gb.push(g);
            let (u, g) = time_once(bytes, iters_a, &mut a);
            a_us.push(u);
            a_gb.push(g);
        }
    }
    (
        TrialSamples {
            us: a_us,
            gb_s: a_gb,
        },
        TrialSamples {
            us: b_us,
            gb_s: b_gb,
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn push_pair(
    results: &mut Vec<BenchResult>,
    group: &'static str,
    bytes: usize,
    iters_a: usize,
    iters_b: usize,
    trials: usize,
    include_pages_per_s: bool,
    name_a: String,
    name_b: String,
    a: impl FnMut(),
    b: impl FnMut(),
) {
    let (sa, sb) = measure_pair(bytes, iters_a, iters_b, trials, a, b);
    results.push(summarize_samples(
        name_a,
        group,
        bytes,
        iters_a,
        sa.us,
        sa.gb_s,
        true,
        include_pages_per_s,
    ));
    results.push(summarize_samples(
        name_b,
        group,
        bytes,
        iters_b,
        sb.us,
        sb.gb_s,
        true,
        include_pages_per_s,
    ));
}

fn measure_single(bytes: usize, iters: usize, trials: usize, mut f: impl FnMut()) -> TrialSamples {
    for _ in 0..WARMUP_ITERS {
        f();
    }
    let mut us = Vec::with_capacity(trials);
    let mut gb = Vec::with_capacity(trials);
    for _ in 0..trials {
        let (u, g) = time_once(bytes, iters, &mut f);
        us.push(u);
        gb.push(g);
    }
    TrialSamples { us, gb_s: gb }
}

#[allow(clippy::too_many_arguments)]
fn push_single(
    results: &mut Vec<BenchResult>,
    group: &'static str,
    name: String,
    bytes: usize,
    iters: usize,
    trials: usize,
    include_pages_per_s: bool,
    f: impl FnMut(),
) {
    let s = measure_single(bytes, iters, trials, f);
    results.push(summarize_samples(
        name,
        group,
        bytes,
        iters,
        s.us,
        s.gb_s,
        false,
        include_pages_per_s,
    ));
}

pub fn run() {
    let cfg = match parse_args(std::env::args().skip(2)) {
        Ok(cfg) => cfg,
        Err(msg) => {
            eprintln!("error: {msg}");
            eprintln!("usage: rustcrawl bench [--json] [--trials N]");
            std::process::exit(2);
        }
    };
    if let Err(e) = run_inner(&cfg) {
        eprintln!("bench error: {e}");
        std::process::exit(1);
    }
}

fn run_inner(cfg: &BenchConfig) -> io::Result<()> {
    let c = rc_native::caps();
    let native_active = rc_native::native_active();
    let backend = active_backend_label(native_active);
    let hash_backend = hash_backend_label(native_active);
    let fma_backend = fma_backend_label(native_active);
    let pipeline_backend = pipeline_backend_label(native_active);

    let html = sample_html(64 * 1024);
    let bytes = html.as_bytes();
    let plain = vec![b'a'; 64 * 1024];
    let mut lower_buf = vec![0u8; bytes.len()];

    let mut results = Vec::with_capacity(26);
    let trials = cfg.trials;

    push_pair(
        &mut results,
        "kernels",
        plain.len(),
        2000,
        2000,
        trials,
        false,
        "find_byte (Rust scalar)".to_string(),
        format!("find_byte ({backend})"),
        || {
            black_box(rc_native::scalar::find_byte(black_box(&plain), b'<'));
        },
        || {
            black_box(rc_native::find_byte(black_box(&plain), b'<'));
        },
    );

    push_pair(
        &mut results,
        "kernels",
        plain.len(),
        2000,
        2000,
        trials,
        false,
        "text_break (Rust scalar)".to_string(),
        format!("text_break ({backend})"),
        || {
            black_box(rc_native::scalar::find_text_break(black_box(&plain)));
        },
        || {
            black_box(rc_native::find_text_break(black_box(&plain)));
        },
    );

    push_pair(
        &mut results,
        "kernels",
        plain.len(),
        2000,
        2000,
        trials,
        false,
        "json_escape (Rust scalar)".to_string(),
        format!("json_escape ({backend})"),
        || {
            black_box(rc_native::scalar::find_json_escape(black_box(&plain)));
        },
        || {
            black_box(rc_native::find_json_escape(black_box(&plain)));
        },
    );

    push_pair(
        &mut results,
        "kernels",
        plain.len(),
        2000,
        2000,
        trials,
        false,
        "prose_special (Rust scalar)".to_string(),
        format!("prose_special ({backend})"),
        || {
            black_box(rc_native::scalar::find_prose_special(black_box(&plain)));
        },
        || {
            black_box(rc_native::find_prose_special(black_box(&plain)));
        },
    );

    let mut lower_buf_b = vec![0u8; bytes.len()];
    push_pair(
        &mut results,
        "kernels",
        bytes.len(),
        2000,
        2000,
        trials,
        false,
        "ascii_lower (Rust scalar)".to_string(),
        format!("ascii_lower ({backend})"),
        || {
            rc_native::scalar::ascii_lower(black_box(bytes), black_box(&mut lower_buf));
        },
        || {
            rc_native::ascii_lower_into(black_box(bytes), black_box(&mut lower_buf_b));
        },
    );

    push_pair(
        &mut results,
        "kernels",
        bytes.len(),
        2000,
        2000,
        trials,
        false,
        "xxh64 (Rust scalar)".to_string(),
        format!("xxh64 ({hash_backend})"),
        || {
            black_box(rc_native::scalar::xxh64(black_box(bytes), 0));
        },
        || {
            black_box(rc_native::xxh64(black_box(bytes), 0));
        },
    );

    push_pair(
        &mut results,
        "kernels",
        bytes.len(),
        2000,
        2000,
        trials,
        false,
        "simhash64 (Rust scalar)".to_string(),
        format!("simhash64 ({backend})"),
        || {
            black_box(rc_native::scalar::simhash64(black_box(bytes)));
        },
        || {
            black_box(rc_native::simhash64(black_box(bytes)));
        },
    );

    push_pair(
        &mut results,
        "kernels",
        bytes.len(),
        2000,
        2000,
        trials,
        false,
        "scan_marks (Rust scalar)".to_string(),
        format!("scan_marks ({backend})"),
        || {
            black_box(scalar_scan_marks(black_box(bytes)));
        },
        || {
            black_box(rc_native::scan_marks(black_box(bytes)));
        },
    );

    push_pair(
        &mut results,
        "kernels",
        bytes.len(),
        2000,
        2000,
        trials,
        false,
        "weigh_utf8 (Rust scalar)".to_string(),
        format!("weigh_utf8 ({backend})"),
        || {
            black_box(scalar_weigh_utf8(black_box(bytes)));
        },
        || {
            black_box(rc_native::weigh_utf8(black_box(bytes)));
        },
    );

    push_pair(
        &mut results,
        "kernels",
        bytes.len(),
        2000,
        2000,
        trials,
        false,
        "word_count (Rust scalar)".to_string(),
        format!("word_count ({backend})"),
        || {
            black_box(scalar_word_count(black_box(bytes)));
        },
        || {
            black_box(rc_native::word_count(black_box(bytes)));
        },
    );

    push_pair(
        &mut results,
        "extraction",
        bytes.len(),
        500,
        500,
        trials,
        true,
        "strip_html (Rust scalar)".to_string(),
        format!("strip_html ({pipeline_backend})"),
        || {
            black_box(rc_native::scalar::strip_html(black_box(&html), 128 * 1024));
        },
        || {
            black_box(rc_native::strip_html_fast(black_box(&html), 128 * 1024));
        },
    );

    push_pair(
        &mut results,
        "extraction",
        bytes.len(),
        500,
        200,
        trials,
        true,
        format!("HTML->MD+Meta+Links ({pipeline_backend})"),
        format!("Full Doc+Chunks+Hashes ({pipeline_backend})"),
        || {
            black_box(rc_native::parse_html_to_doc(black_box(&html), true, 128 * 1024).unwrap());
        },
        || {
            black_box(
                parse_html_document(
                    "https://example.com/",
                    &html,
                    ParseOpts {
                        mode: ExtractMode::Markdown,
                        only_main: true,
                        max_bytes: 256 * 1024,
                        include_chunks: true,
                        x_robots_tag: None,
                        link_header: None,
                    },
                )
                .unwrap(),
            );
        },
    );

    push_single(
        &mut results,
        "extraction",
        format!("distill_html ({pipeline_backend})"),
        bytes.len(),
        200,
        trials,
        true,
        || {
            let d = rc_native::distill_html(
                black_box(&html),
                &rc_native::DistillOpts {
                    url: "https://example.com/".into(),
                    plain_text: false,
                    keep_title: true,
                    keep_all: false,
                    skip_links: false,
                    max_bytes: 0,
                },
            )
            .unwrap();
            black_box(d);
        },
    );

    let a: Vec<f32> = (0..768).map(|i| (i as f32 * 0.01).sin()).collect();
    let b: Vec<f32> = (0..768).map(|i| (i as f32 * 0.02).cos()).collect();
    push_pair(
        &mut results,
        "vector",
        768 * 8,
        50_000,
        50_000,
        trials,
        false,
        "dot_f32 (Rust scalar)".to_string(),
        format!("dot_f32 ({fma_backend})"),
        || {
            black_box(rc_native::scalar::dot_f32(black_box(&a), black_box(&b)));
        },
        || {
            black_box(rc_native::dot_f32(black_box(&a), black_box(&b)));
        },
    );

    let mut out = io::stdout().lock();
    if cfg.json {
        let report = BenchReport {
            version: env!("CARGO_PKG_VERSION"),
            arch: std::env::consts::ARCH,
            native_active,
            caps: CapsSnapshot {
                compiled_native: c.compiled_native,
                avx2_fma: c.avx2_fma,
                popcnt: c.popcnt,
                bmi1: c.bmi1,
                bmi2: c.bmi2,
            },
            synthetic_input_bytes: bytes.len(),
            trials,
            interleaved_order: results.iter().all(|r| r.interleaved_order),
            benchmarks: results,
        };
        serde_json::to_writer_pretty(&mut out, &report).map_err(io::Error::other)?;
        writeln!(out)?;
        return Ok(());
    }

    writeln!(
        out,
        "RustCrawl Synthetic 64 KiB EN/JA HTML Micro-Benchmark ({trials} trials, alternating AB/BA)"
    )?;
    writeln!(
        out,
        "arch={} native={} compiled_native={} avx2_fma={} popcnt={} bmi1={} bmi2={} input_bytes={}",
        std::env::consts::ARCH,
        native_active,
        c.compiled_native,
        c.avx2_fma,
        c.popcnt,
        c.bmi1,
        c.bmi2,
        bytes.len()
    )?;

    writeln!(
        out,
        "\n=== Low-Level Kernels (synthetic 64 KiB input, 2000 iters, {trials} trials, AB/BA) ==="
    )?;
    writeln!(
        out,
        "{:<36} {:>10} {:>10} {:>10}",
        "Kernel", "Med GB/s", "Med us", "IQR us"
    )?;
    for r in results.iter().filter(|r| r.group == "kernels") {
        writeln!(
            out,
            "{:<36} {:>10.2} {:>10.2} {:>10.3}",
            r.name, r.median_gb_s, r.median_us, r.iqr_us
        )?;
    }

    writeln!(
        out,
        "\n=== End-to-End Synthetic 64 KiB EN/JA HTML Extraction ({trials} trials, AB/BA paired / single) ==="
    )?;
    writeln!(
        out,
        "{:<44} {:>10} {:>10} {:>10} {:>12}",
        "Pipeline", "Med GB/s", "Med us", "IQR us", "pages/s"
    )?;
    for r in results.iter().filter(|r| r.group == "extraction") {
        writeln!(
            out,
            "{:<44} {:>10.2} {:>10.2} {:>10.3} {:>12.0}",
            r.name,
            r.median_gb_s,
            r.median_us,
            r.iqr_us,
            r.pages_per_s.unwrap_or(0.0)
        )?;
    }

    writeln!(
        out,
        "\n=== Vector Similarity (synthetic 768-dim f32, 50000 iters, {trials} trials, AB/BA) ==="
    )?;
    writeln!(
        out,
        "{:<36} {:>10} {:>10} {:>10}",
        "Kernel", "Med GB/s", "Med us", "IQR us"
    )?;
    for r in results.iter().filter(|r| r.group == "vector") {
        writeln!(
            out,
            "{:<36} {:>10.2} {:>10.4} {:>10.4}",
            r.name, r.median_gb_s, r.median_us, r.iqr_us
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_handles_json_and_trials() {
        let cfg = parse_args(["--json", "--trials", "3"].into_iter().map(String::from)).unwrap();
        assert!(cfg.json);
        assert_eq!(cfg.trials, 3);

        let cfg = parse_args(["--trials=7"].into_iter().map(String::from)).unwrap();
        assert!(!cfg.json);
        assert_eq!(cfg.trials, 7);

        assert!(parse_args(["--trials", "0"].into_iter().map(String::from)).is_err());
        assert!(parse_args(["--unknown"].into_iter().map(String::from)).is_err());
    }

    #[test]
    fn backend_labels_reflect_native_active() {
        assert_eq!(active_backend_label(false), "dispatch (fallback)");
        assert_eq!(hash_backend_label(false), "dispatch (fallback)");
        assert_eq!(fma_backend_label(false), "dispatch (fallback)");
        assert_eq!(pipeline_backend_label(false), "dispatch (fallback)");

        let active = active_backend_label(true);
        assert!(active == "native (AVX2)" || active == "native (portable)");
    }

    #[test]
    fn measure_pair_alternates_ab_ba_order() {
        let order = std::cell::RefCell::new(Vec::new());
        let (sa, sb) = measure_pair(
            64,
            1,
            1,
            4,
            || order.borrow_mut().push('A'),
            || order.borrow_mut().push('B'),
        );
        assert_eq!(sa.us.len(), 4);
        assert_eq!(sa.gb_s.len(), 4);
        assert_eq!(sb.us.len(), 4);
        assert_eq!(sb.gb_s.len(), 4);
        assert_eq!(
            &order.borrow()[WARMUP_ITERS * 2..],
            &['A', 'B', 'B', 'A', 'A', 'B', 'B', 'A']
        );
    }

    #[test]
    fn percentile_sorted_matches_five_trial_quartiles() {
        let s = [1.0, 2.0, 3.0, 4.0, 5.0];
        assert_eq!(percentile_sorted(&s, 0.25), 2.0);
        assert_eq!(percentile_sorted(&s, 0.5), 3.0);
        assert_eq!(percentile_sorted(&s, 0.75), 4.0);
        assert_eq!(percentile_sorted(&[7.0], 0.5), 7.0);
    }

    #[test]
    fn scalar_baselines_match_native_dispatch() {
        let html = sample_html(64 * 1024);
        let bytes = html.as_bytes();
        assert_eq!(scalar_scan_marks(bytes), rc_native::scan_marks(bytes));
        assert_eq!(scalar_weigh_utf8(bytes), rc_native::weigh_utf8(bytes));
        assert_eq!(scalar_word_count(bytes), rc_native::word_count(bytes));
        assert_eq!(
            rc_native::scalar::find_json_escape(bytes),
            rc_native::find_json_escape(bytes)
        );
        let plain = vec![b'a'; 4096];
        assert_eq!(scalar_scan_marks(&plain), rc_native::scan_marks(&plain));
        assert_eq!(scalar_weigh_utf8(&plain), rc_native::weigh_utf8(&plain));
        assert_eq!(scalar_word_count(&plain), rc_native::word_count(&plain));
        assert_eq!(
            rc_native::scalar::find_json_escape(&plain),
            rc_native::find_json_escape(&plain)
        );
    }

    #[test]
    fn interleaved_order_flag_tracks_pair_vs_single() {
        let mut results = Vec::new();
        push_pair(
            &mut results,
            "g",
            16,
            1,
            1,
            2,
            false,
            "a".into(),
            "b".into(),
            || {},
            || {},
        );
        push_single(&mut results, "g", "c".into(), 16, 1, 2, false, || {});
        assert!(results[0].interleaved_order);
        assert!(results[1].interleaved_order);
        assert!(!results[2].interleaved_order);
    }
}
