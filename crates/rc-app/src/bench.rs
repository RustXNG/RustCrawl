//! Benchmarks for the zero-DOM C11+ASM engine vs scalar Rust baselines.

use std::hint::black_box;
use std::io::{self, Write};
use std::time::Instant;

use rc_engine::doc::{ExtractMode, ParseOpts, parse_html_document};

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

fn measure(bytes: usize, iters: usize, mut f: impl FnMut()) -> (f64, f64) {
    for _ in 0..8 {
        f();
    }
    let t0 = Instant::now();
    for _ in 0..iters {
        f();
    }
    let dt = t0.elapsed().as_secs_f64();
    let gb_s = (bytes * iters) as f64 / dt / 1e9;
    let us = dt / iters as f64 * 1e6;
    (gb_s, us)
}

pub fn run() {
    let _ = run_inner();
}

fn run_inner() -> io::Result<()> {
    let mut out = io::stdout().lock();
    let c = rc_native::caps();
    writeln!(
        out,
        "RustCrawl Zero-DOM Bench | native={} avx2_fma={} popcnt={} bmi1={} bmi2={}",
        rc_native::native_active(),
        c.avx2_fma,
        c.popcnt,
        c.bmi1,
        c.bmi2
    )?;

    let html = sample_html(64 * 1024);
    let bytes = html.as_bytes();
    let plain = vec![b'a'; 64 * 1024];
    let mut lower_buf = vec![0u8; bytes.len()];

    writeln!(out, "\n=== Low-Level Kernels (64 KiB, 2000 iters) ===")?;
    writeln!(out, "{:<28} {:>10} {:>10}", "Kernel", "GB/s", "us/iter")?;

    let (g, u) = measure(plain.len(), 2000, || {
        black_box(rc_native::scalar::find_byte(black_box(&plain), b'<'));
    });
    writeln!(
        out,
        "{:<28} {:>10.2} {:>10.2}",
        "find_byte (Rust scalar)", g, u
    )?;
    let (g, u) = measure(plain.len(), 2000, || {
        black_box(rc_native::find_byte(black_box(&plain), b'<'));
    });
    writeln!(
        out,
        "{:<28} {:>10.2} {:>10.2}",
        "find_byte (ASM AVX2)", g, u
    )?;

    let (g, u) = measure(plain.len(), 2000, || {
        black_box(rc_native::scalar::find_text_break(black_box(&plain)));
    });
    writeln!(
        out,
        "{:<28} {:>10.2} {:>10.2}",
        "text_break (Rust scalar)", g, u
    )?;
    let (g, u) = measure(plain.len(), 2000, || {
        black_box(rc_native::find_text_break(black_box(&plain)));
    });
    writeln!(
        out,
        "{:<28} {:>10.2} {:>10.2}",
        "text_break (ASM AVX2)", g, u
    )?;

    let (g, u) = measure(bytes.len(), 2000, || {
        rc_native::scalar::ascii_lower(black_box(bytes), black_box(&mut lower_buf));
    });
    writeln!(
        out,
        "{:<28} {:>10.2} {:>10.2}",
        "ascii_lower (Rust scalar)", g, u
    )?;
    let (g, u) = measure(bytes.len(), 2000, || {
        let mut dst = black_box(bytes).to_vec();
        rc_native::ascii_lower_in_place(&mut dst);
        black_box(dst);
    });
    writeln!(
        out,
        "{:<28} {:>10.2} {:>10.2}",
        "ascii_lower (ASM+copy)", g, u
    )?;

    let (g, u) = measure(bytes.len(), 2000, || {
        black_box(rc_native::scalar::xxh64(black_box(bytes), 0));
    });
    writeln!(out, "{:<28} {:>10.2} {:>10.2}", "xxh64 (Rust scalar)", g, u)?;
    let (g, u) = measure(bytes.len(), 2000, || {
        black_box(rc_native::xxh64(black_box(bytes), 0));
    });
    writeln!(out, "{:<28} {:>10.2} {:>10.2}", "xxh64 (C11)", g, u)?;

    writeln!(
        out,
        "\n=== End-to-End 64 KiB HTML Extraction (Zero DOM) ==="
    )?;
    writeln!(
        out,
        "{:<28} {:>10} {:>10} {:>12}",
        "Pipeline", "GB/s", "us/page", "pages/s"
    )?;

    let (g, u) = measure(bytes.len(), 500, || {
        black_box(rc_native::scalar::strip_html(black_box(&html), 128 * 1024));
    });
    writeln!(
        out,
        "{:<28} {:>10.2} {:>10.2} {:>12.0}",
        "strip_html (Rust scalar)",
        g,
        u,
        1e6 / u
    )?;

    let (g, u) = measure(bytes.len(), 500, || {
        black_box(rc_native::strip_html_fast(black_box(&html), 128 * 1024));
    });
    writeln!(
        out,
        "{:<28} {:>10.2} {:>10.2} {:>12.0}",
        "strip_html (C11+ASM)",
        g,
        u,
        1e6 / u
    )?;

    let (g, u) = measure(bytes.len(), 500, || {
        black_box(rc_native::parse_html_to_doc(black_box(&html), true, 128 * 1024).unwrap());
    });
    writeln!(
        out,
        "{:<28} {:>10.2} {:>10.2} {:>12.0}",
        "HTML->MD+Meta+Links (C11)",
        g,
        u,
        1e6 / u
    )?;

    let (g, u) = measure(bytes.len(), 200, || {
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
    });
    writeln!(
        out,
        "{:<28} {:>10.2} {:>10.2} {:>12.0}",
        "Full Doc+Chunks+Hashes",
        g,
        u,
        1e6 / u
    )?;

    let a: Vec<f32> = (0..768).map(|i| (i as f32 * 0.01).sin()).collect();
    let b: Vec<f32> = (0..768).map(|i| (i as f32 * 0.02).cos()).collect();
    writeln!(
        out,
        "\n=== Vector Similarity (768-dim f32, 50000 iters) ==="
    )?;
    let (g, u) = measure(768 * 8, 50_000, || {
        black_box(rc_native::scalar::dot_f32(black_box(&a), black_box(&b)));
    });
    writeln!(
        out,
        "{:<28} {:>10.2} {:>10.4}",
        "dot_f32 (Rust scalar)", g, u
    )?;
    let (g, u) = measure(768 * 8, 50_000, || {
        black_box(rc_native::dot_f32(black_box(&a), black_box(&b)));
    });
    writeln!(
        out,
        "{:<28} {:>10.2} {:>10.4}",
        "dot_f32 (ASM AVX2+FMA)", g, u
    )?;
    Ok(())
}
