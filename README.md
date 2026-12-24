<p align="center">
  <img src="assets/icon.svg" width="76" height="76" alt="RustCrawl logo">
</p>

<h1 align="center">RustCrawl</h1>

<p align="center">
  <strong>Zero-DOM streaming web crawler and Markdown extractor built in Rust, C11, and x86_64 AVX2 assembly.</strong><br>
  A single 10&nbsp;MiB binary. No Redis. No Node.js. No browser required for static pages.
</p>

<p align="center">
  <a href="https://github.com/RustXNG/RustCrawl/actions/workflows/ci.yml"><img src="https://github.com/RustXNG/RustCrawl/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-AGPL--3.0--or--later-blue.svg" alt="License: AGPL-3.0-or-later"></a>
  <img src="https://img.shields.io/badge/rust-1.89%2B-orange.svg" alt="Rust 1.89+">
  <img src="https://img.shields.io/badge/native-C11%20%2B%20AVX2%2FFMA-informational.svg" alt="C11 + AVX2/FMA">
</p>

---

Most web-to-Markdown pipelines haul around Redis queues, V8 runtimes, and full DOM trees just to turn HTML into text an AI agent can read. **RustCrawl** skips all of it. It parses HTML into clean Markdown, metadata, links, and JSON-LD in a **single linear pass over the raw bytes**, then streams results immediately over **NDJSON**, **SSE**, or **MCP stdio**.

Pair it with [RustXNG](https://github.com/RustXNG/RustXNG) for self-hosted metasearch + live extraction with zero third-party API keys.

## Why RustCrawl

| | Heavy SaaS / Node+Redis stacks | RustCrawl |
| --- | --- | --- |
| **Deployment** | Multiple services (API, workers, Redis, DB) | One `10.1 MiB` binary (or one Docker container) |
| **HTML parsing** | Full DOM tree + GC pressure | Zero-DOM single-pass C11 + AVX2/FMA ASM (`O(N)`, fixed stack) |
| **Delivery model** | Job submission + poll loop | Live NDJSON / SSE streaming + async runs + webhooks |
| **Search + Read** | Separate paid search layer | Native [RustXNG](https://github.com/RustXNG/RustXNG) integration (`/search`) |
| **AI agent support** | Separate MCP wrapper | Built-in `rustcrawl mcp` stdio server |
| **Change tracking** | External storage add-on | Built-in LCS unified diff keyed by `(url, only_main)` |
| **Near-dup filtering** | Often omitted | Built-in SimHash64 (English + CJK UTF-8 shingles) |
| **Network safety** | Varies by deployment | DNS-pinned SSRF checks, hop-0 header policy, LRU `robots.txt` |

## Architecture

```mermaid
flowchart LR
    Client["CLI / HTTP / AI Agent (MCP)"] --> App["rc-app<br/>Axum · NDJSON · SSE · MCP stdio"]
    App --> Engine["rc-engine<br/>SSRF-safe HTTP/2 · robots.txt · Sitemaps<br/>Priority Frontier · Watch Diffs · Runs"]
    Engine --> Native["rc-native (C11 + x86_64 AVX2/FMA ASM)<br/>Zero-DOM HTML → MD · Meta · Links · JSON-LD<br/>XXH64 · SimHash64 · SIMD Byte Scanners"]
    Engine -. "optional" .-> RustXNG["RustXNG<br/>Metasearch (/search)"]
    Native -. "portable fallback" .-> Scalar["Safe Rust Scalar Backend"]
```

All `unsafe` FFI code is isolated inside `crates/rc-native` behind RAII drop guards and cached runtime CPU feature detection (`AVX2 + FMA + POPCNT + BMI1 + BMI2`). Non-x86_64 targets (such as ARM64) compile and run automatically with the safe Rust fallback.

## Benchmarks

Measured on an AMD Ryzen 7 5700X (`--release`, 64&nbsp;KiB real-world-shaped mixed EN/JA HTML containing headings, nested lists, fenced code, tables, links, and JSON-LD). Reproduce on your machine with:

```bash
cargo run --release -- bench
```

| Kernel / Pipeline | Rust Scalar | C11 / AVX2+FMA ASM | Throughput |
| --- | ---: | ---: | ---: |
| `find_byte` | 2.62 GB/s (24.99 µs) | **60.28 GB/s (1.09 µs)** | ~23x faster |
| `text_break` (`<`, `&`, `\0`) | 1.18 GB/s (55.61 µs) | **35.45 GB/s (1.85 µs)** | ~30x faster |
| `ascii_lower` | 17.47 GB/s | **20.92 GB/s** | ~1.2x faster |
| `xxh64` | 9.26 GB/s | **12.36 GB/s** | ~1.3x faster |
| `strip_html` | 8,056 pages/s (124 µs) | **10,113 pages/s (99 µs)** | ~1.3x faster |
| `HTML -> MD + Meta + Links + JSON-LD` | — | **3,395 pages/s (295 µs)** | single pass |
| `Full Doc + Chunks + XXH64 + SimHash + SHA-256` | — | **1,270 pages/s (787 µs)** | end to end |
| `dot_f32` (768-dim embedding) | 11.59 GB/s (0.530 µs) | **132.02 GB/s (0.047 µs)** | ~11x faster |

Numbers vary with CPU frequency and background load; under idle boost on the same CPU, `HTML -> MD + Meta + Links + JSON-LD` reaches **~5,100 pages/s** (`196 µs`).

## Quick Start

### Build from source

Requires Rust `1.89+` and `clang` (on Linux x86_64 for native kernels; other platforms fall back automatically).

```bash
git clone https://github.com/RustXNG/RustCrawl.git
cd RustCrawl
cargo build --release
./target/release/rustcrawl serve --bind 127.0.0.1:8080
```

### Docker

```bash
docker build -t rustcrawl .
docker run --rm -p 8080:8080 rustcrawl
```

## CLI

```bash
# Single page to Markdown, metadata, links, JSON-LD, and hashes
rustcrawl fetch https://example.com --mode markdown --chunks

# Stream a crawl as live NDJSON (summary printed to stderr)
rustcrawl crawl https://example.com --pages 50 --depth 2 --concurrency 8

# Discover URLs from robots.txt, sitemaps (.xml / .xml.gz), and seed links
rustcrawl discover https://example.com --limit 500 --filter docs

# Track changes with LCS unified diffs persisted to disk
rustcrawl watch https://example.com --watch-file watches.json

# Reproduce native vs scalar benchmarks
rustcrawl bench
```

## HTTP & Streaming API

| Endpoint | Purpose |
| --- | --- |
| `POST /fetch` · `GET /fetch?url=...` | Fetch one URL and extract Markdown, plain text, or full raw HTML + Markdown. |
| `POST /batch` | Fetch up to 256 URLs concurrently. Pass `stream: true` (or `Accept: application/x-ndjson`) for live NDJSON streaming, or omit for an async run. |
| `POST /crawl` | Priority-frontier crawl with sitemap seeding, SimHash64 dedup, regex path filters, and per-host `Crawl-delay`. Supports NDJSON streaming and async runs. |
| `POST /discover` · `GET /discover?url=...` | Sitemap, gzip index, and seed-link discovery with substring filtering. |
| `POST /watch` · `GET /watches` | Record page snapshots and return LCS unified diffs keyed by `(url, only_main)`. |
| `POST /search` | Search via [RustXNG](https://github.com/RustXNG/RustXNG) and optionally extract full page content in parallel (`fetch_content: true`, NDJSON streaming supported). |
| `GET /runs` · `GET/DELETE /runs/{id}` | List, paginate, or cancel async batch/crawl runs. |
| `GET /runs/{id}/stream` | Subscribe to live run events over Server-Sent Events (SSE). |
| `GET /health` · `GET /metrics` | Runtime capabilities, active runs, and Prometheus counters. |

### Examples

```bash
# Fetch clean Markdown + chunks
curl -sS http://127.0.0.1:8080/fetch \
  -H 'content-type: application/json' \
  -d '{"url":"https://example.com","mode":"markdown","chunks":true}'

# Live NDJSON crawl stream
curl -N http://127.0.0.1:8080/crawl \
  -H 'content-type: application/json' \
  -d '{"url":"https://example.com","pages":20,"depth":2,"stream":true}'

# Search via RustXNG and extract Markdown from the top 5 hits
curl -N http://127.0.0.1:8080/search \
  -H 'content-type: application/json' \
  -d '{"query":"rust async runtime","limit":5,"fetch_content":true,"stream":true}'
```

## MCP Server (AI Agents)

RustCrawl ships a zero-dependency stdio MCP server (`rustcrawl mcp`) with `fetch_page`, `discover_site`, `crawl_site`, `watch_page`, and (when `RUSTXNG_URL` is set) `search_and_read`.

```json
{
  "mcpServers": {
    "rustcrawl": {
      "command": "/path/to/rustcrawl",
      "args": ["mcp", "--rustxng-url", "http://127.0.0.1:8080"]
    }
  }
}
```

## RustXNG Integration

RustCrawl and [RustXNG](https://github.com/RustXNG/RustXNG) work cleanly in both directions over HTTP:

1. **RustCrawl → RustXNG**: Start RustCrawl with `RUSTXNG_URL=http://127.0.0.1:8888` (and optional `RUSTXNG_TOKEN`) to power `/search` and the MCP `search_and_read` tool with parallel zero-DOM Markdown extraction.
2. **RustXNG → RustCrawl**: Point RustXNG's `[fetch]` backend at a running RustCrawl server (`provider = "rustcrawl"`) to delegate page fetching and Markdown extraction.

## Configuration (Environment Variables)

| Variable | Description |
| --- | --- |
| `RUSTCRAWL_TOKEN` | Optional Bearer token required on all API endpoints (constant-time comparison). |
| `RUSTXNG_URL` | Base URL of a RustXNG server for `/search` and MCP `search_and_read`. |
| `RUSTXNG_TOKEN` | Optional Bearer token forwarded to `RUSTXNG_URL`. |

## Security Model

- **DNS-pinned SSRF protection**: Rejects non-HTTP(S) schemes, embedded credentials, `localhost`, loopback, RFC 1918, CGNAT, link-local, ULA, documentation, NAT64, 6to4, IPv4-compatible (`::a.b.c.d`), and IPv4-mapped reserved addresses at URL validation time and again at DNS resolution. Proxies are disabled on the public fetcher so remote DNS cannot bypass checks.
- **Redirect & header hygiene**: Every redirect hop is re-validated (up to 5 hops). Caller-supplied headers and conditional validators are sent only on hop 0. Webhook dispatch blocks `Host`, `Connection`, `Content-Length`, `Transfer-Encoding`, and signature header spoofing, and validates target URLs against the same SSRF rules.
- **Bounded resources**: Per-response body caps, gzip sitemap decompression cap (16&nbsp;MiB), per-run byte cap (64&nbsp;MiB), terminal-only run eviction, HTML tag attribute cap (256), and non-recursive fixed parser stack (512 frames).
- **Sanitizer-tested native code**: The C11 and AVX2 assembly kernels are verified in CI with AddressSanitizer and UndefinedBehaviorSanitizer.

## License

Distributed under **AGPL-3.0-or-later**. See [LICENSE](LICENSE).
