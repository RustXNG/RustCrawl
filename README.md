<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/wordmark-dark.png">
    <img src="assets/wordmark-light.png" alt="RustCrawl" width="360">
  </picture>
</h1>

<p align="center">
  Adaptive 5-tier web crawler and content extractor in Rust, C11, and x86_64 AVX2 assembly. CLI (<code>auto</code>, <code>map</code>, <code>daemon</code>), embedded QuickJS-NG sandbox, native PDF/Office parsing, pure-Rust Chrome CDP, HTTP API, NDJSON/SSE streaming, Firecrawl <code>/v1/*</code> endpoints, and MCP in one binary.
</p>

<p align="center">
  <a href="README.ja.md">日本語</a> · <a href="README.ko.md">한국어</a> · <a href="#examples">Examples</a> · <a href="#firecrawl-migration">Migration</a> · <a href="#benchmarks">Benchmarks</a> · <a href="#install">Install</a> · <a href="https://github.com/RustXNG/RustXNG">RustXNG</a>
</p>

```bash
cargo install rustcrawl --locked
rustcrawl auto https://tokio.rs/tokio/tutorial --outline
rustcrawl serve
```

Static pages, SPAs (via embedded QuickJS-NG), PDFs, and Office documents (`docx`/`xlsx`/`pptx`) work out of the box with no Redis or Node.js required; Chrome CDP is used only when a page requires a full browser. `rustcrawl serve` binds to `http://127.0.0.1:8080` by default.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/bench-dark.png">
    <img src="assets/bench-light.png" alt="64 KiB HTML to Markdown throughput: RustCrawl 4,391 pages/sec vs Firecrawl official image 27 to 103 pages/sec." width="740">
  </picture>
</p>

## Examples

### Adaptive CLI (`auto`, `map`, `daemon`)

```bash
# 5-tier adaptive extraction: site readers -> HTTP/embedded/PDF/Office -> QuickJS-NG -> Chrome CDP -> archive
rustcrawl auto https://tokio.rs/tokio/tutorial
rustcrawl auto https://tokio.rs/tokio/tutorial --outline
rustcrawl auto https://tokio.rs/tokio/tutorial --section "Spawning" --wrap-untrusted
rustcrawl auto https://tokio.rs/tokio/tutorial --query "spawn join handle" --token-budget 1000
rustcrawl auto ./report.pdf --tables --json
rustcrawl auto ./spec.docx --md

# High-throughput streaming NDJSON batch with checkpoint resume
cat urls.txt | rustcrawl auto --stdin --concurrency 8 --checkpoint done.jsonl

# Discover site URLs and manage the shared Linux Chrome daemon
rustcrawl map https://tokio.rs --limit 100 --json
rustcrawl daemon status
```

### Fetch (HTTP API)

```bash
curl -s http://127.0.0.1:8080/fetch \
  -H 'content-type: application/json' \
  -d '{"url":"https://tokio.rs/tokio/tutorial","mode":"markdown"}'
```

```json
{
  "elapsed_ms": 48,
  "doc": {
    "url": "https://tokio.rs/tokio/tutorial",
    "content": "# Tutorial | Tokio\n\nTokio is an asynchronous runtime for Rust.",
    "meta": { "title": "Tutorial | Tokio", "lang": "en", "status": 200 },
    "links": ["https://tokio.rs/tokio/tutorial/spawning"],
    "xxh64": "4a1d0c9f7e22b813",
    "simhash64": "9102f4b8c3d7a651",
    "spa_hint": false,
    "parse_us": 196
  }
}
```

<details>
<summary><b>Crawl</b> (<code>POST /crawl</code>, NDJSON stream)</summary>

```bash
curl -sN http://127.0.0.1:8080/crawl \
  -H 'content-type: application/json' \
  -d '{"url":"https://example.com","pages":20,"depth":2,"stream":true}'
```

Omit `"stream": true` to run asynchronously and subscribe via `GET /runs/{id}/stream` (SSE).

</details>

<details>
<summary><b>Discover</b> (<code>GET /discover</code>)</summary>

```bash
curl -sG 'http://127.0.0.1:8080/discover' \
  --data-urlencode 'url=https://example.com' -d filter=docs -d limit=100
```

</details>

<details>
<summary><b>Watch</b> (<code>POST /watch</code>, LCS diff)</summary>

```bash
curl -s http://127.0.0.1:8080/watch \
  -H 'content-type: application/json' \
  -d '{"url":"https://example.com","only_main":true}'
```

Pass `--watch-file watches.json` to persist snapshots atomically (`0600`).

</details>

<details>
<summary><b>Search + Read</b> (<code>POST /search</code> via RustXNG)</summary>

```bash
RUSTXNG_URL=http://127.0.0.1:29483 ./target/release/rustcrawl serve
```

```bash
curl -sN http://127.0.0.1:8080/search \
  -H 'content-type: application/json' \
  -d '{"query":"tokio runtime","limit":5,"search_mode":"hybrid","explain":true,"fetch_content":true,"stream":true}'
```

</details>

## Firecrawl Migration

Point an existing Firecrawl client at `http://127.0.0.1:8080`. All `/v1/*` routes reuse the native engine, auth, and SSRF guards.

| Firecrawl endpoint | RustCrawl backend | Notes |
| --- | --- | --- |
| `POST /v1/scrape` | `/fetch` | Supports `markdown`, `html`, `rawHtml`, `links`, `includeTags`, `excludeTags`, `changeTracking` (LCS diff) |
| `POST /v1/batch/scrape`, `GET`/`DELETE /{id}` | `/batch`, `/runs/{id}` | Async run store with pagination and cancel |
| `POST /v1/crawl`, `GET`/`DELETE /{id}` | `/crawl`, `/runs/{id}` | Priority frontier, `Crawl-delay`, SimHash64 dedup |
| `POST /v1/map` | `/discover` | `robots.txt` sitemaps, gzip XML, seed links |
| `POST /v1/search` | `/search` | Backed by RustXNG (`RUSTXNG_URL`), supports `tbs` and `scrapeOptions` |
| `POST /v1/extract` | `/fetch` | JSON-LD / metadata by default, or OpenAI-compatible LLM when `RUSTCRAWL_LLM_URL` is set (`501` otherwise) |

`actions`, `waitFor`, and `screenshot` require a headless browser and return explicit `warning` fields. Pages with SPA markers set `metadata.spaHint = true` (re-render with `RUSTCRAWL_RENDERER_CMD="node tools/renderer.mjs"`).

## MCP

```json
{
  "mcpServers": {
    "rustcrawl": {
      "command": "rustcrawl",
      "args": ["mcp", "--rustxng-url", "http://127.0.0.1:29483"]
    }
  }
}
```

| Tool | Behavior |
| --- | --- |
| `fetch_page` | Adaptive extraction (`tier`, `outline`, `section`, `query`, `tables`, `select`, `max_chars`, `token_budget`, `wrap_untrusted`, `archive_fallback`) with metadata, links, and JSON-LD |
| `discover_site` | Sitemap and seed-link URL enumeration |
| `crawl_site` | Priority crawl obeying `robots.txt`, `Crawl-delay`, and SimHash64 dedup |
| `watch_page` | Snapshot comparison with LCS line diff and `ETag`/`Last-Modified` 304 revalidation |
| `search_and_read` | RustXNG metasearch with full RustXNG search options, rich response fields, and parallel Markdown extraction |

## Install

- **crates.io** (Rust 1.89+; `clang` on Linux x86_64/aarch64 and Apple silicon; other targets or `--no-default-features` use the pure-Rust fallback with main-content filtering, metadata, and link extraction):

  ```bash
  cargo install rustcrawl --locked
  ```

- **Docker (GHCR)**:

  ```bash
  docker run --rm -p 127.0.0.1:8080:8080 ghcr.io/rustxng/rustcrawl:latest
  ```

  *(Minimal runtime image: does not bundle `pdftotext` or Node/Playwright for `tools/renderer.mjs`.)*

- **Source**:

  ```bash
  git clone https://github.com/RustXNG/RustCrawl.git
  cd RustCrawl
  cargo build --release --locked
  ```

CLI subcommands: `auto`, `map`, `daemon`, `serve`, `mcp`, `fetch`, `crawl`, `discover`, `watch`, `update`, `bench`.

Update an existing installation with `rustcrawl update` (GitHub Release with mandatory `SHA256SUMS` verification) or `rustcrawl update --from <repo-dir>`.

## HTTP API

| Endpoint | Description |
| --- | --- |
| `GET` / `POST /fetch` | Single URL (`mode`: `markdown`, `text`, `full`) |
| `POST /batch` | Up to 256 URLs (NDJSON stream or async run) |
| `POST /crawl` | Priority crawl with SimHash64 dedup and regex filters |
| `GET` / `POST /discover` | Sitemap and seed-link discovery |
| `POST /watch`, `GET /watches` | LCS diff change tracking (keyed by URL, `only_main`, mode, custom headers, tag filters, and optional `watch_id`) |
| `POST /search` | RustXNG metasearch with `mode: "full"` (including `raw` HTML), `full=1`, `relevance_score`, `search_mode`, `explain`, `include_evidence` |
| `GET /runs`, `GET` / `DELETE /runs/{id}` | List, paginate, or cancel runs (max 32 active, 128 MiB store cap) |
| `GET /runs/{id}/stream` | SSE event stream (closes on completion; emits `lagged` on drop) |
| `POST /mcp` | Streamable HTTP MCP endpoint (same tools as `rustcrawl mcp` stdio) |
| `GET /health`, `GET /metrics` | Capabilities and Prometheus counters |

<details>
<summary>Environment variables and security limits</summary>

- `RUSTCRAWL_TOKEN` / `RUSTCRAWL_KEYS`: optional single or comma-separated Bearer API keys (SHA-256 constant-time check). When unset, requests must carry a loopback or bind-address `Host` header and must not carry a cross-site `Origin`/`Referer` to block DNS rebinding and blind GET CSRF.
- `RUSTCRAWL_RATE_LIMIT`: optional per-key / per-IP limit (requests per minute; returns `429` + `Retry-After`).
- `RUSTCRAWL_TRUST_PROXY_HEADERS` / `--trust-proxy-headers`: opt-in `X-Forwarded-For` rate-limit bucketing (enable only behind a trusted reverse proxy).
- `RUSTCRAWL_PROXY` / `--proxy`, `RUSTCRAWL_ALLOW_PRIVATE_PROXY` / `--allow-private-proxy`, `RUSTCRAWL_ALLOWED_CIDRS` / `--allow-cidr`: opt-in egress proxy and target CIDR allowlist controls.
- `RUSTCRAWL_RUNS_FILE`: optional path for atomic `0600` persistence of completed async runs (`/crawl`, `/batch`, `/v1/crawl`, `/v1/batch/scrape` also accept a `webhook` field with `x-rustcrawl-sig: sha256=…` HMAC signing).
- `RUSTCRAWL_LLM_URL` / `RUSTCRAWL_LLM_KEY` / `RUSTCRAWL_LLM_MODEL`: optional OpenAI-compatible endpoint for `/v1/extract` prompt/schema mode (non-local redirects use DNS-pinned public resolution).
- `RUSTXNG_URL`: base URL for `/search`, `/v1/search`, and MCP `search_and_read` (uses a dedicated client so loopback/internal hostnames resolve; fetched hit URLs still use the SSRF-pinned client).
- `RUSTXNG_TOKEN`: optional Bearer token forwarded to `RUSTXNG_URL`.
- `RUSTCRAWL_RENDERER_CMD`: optional executable invoked directly (no shell, URL as `argv[1]`) routed through a loopback DNS-pinning egress proxy with `NO_PROXY` cleared (bundled script: `tools/renderer.mjs`).
- Native pure-Rust PDF (with table reconstruction, CJK/ToUnicode, and empty-password RC4/AES-128 decryption; optional `pdftotext` fallback only for unsupported encodings) and Office (`docx` with footnotes/endnotes, `xlsx` Markdown/TSV, `pptx` with speaker notes) extraction work without external tools.
- Embedded QuickJS-NG C11 micro-DOM sandbox enforces strict memory, stack, CSS selector, DOM depth, subrequest (`GET`/`HEAD`), and wall-clock limits.
- Chrome CDP fetches under `--public-only` route browser traffic through an embedded loopback DNS-pinning HTTP/`CONNECT` egress proxy (`--disable-quic`, non-proxied WebRTC UDP disabled, `0700` private profile dir, and same-origin `Fetch.requestPaused` header scoping).
- SQLite WAL cache (`0700` dir, `0600` files, `O_NOFOLLOW`) isolates `public_only` vs private entries across all 5 tables.
- SSRF guard pins DNS and blocks non-HTTP(S), credentials, `localhost`, loopback, RFC 1918, CGNAT, link-local, ULA, documentation, NAT64 (`64:ff9b::/96`, `64:ff9b:1::/48`), SIIT, 6to4, benchmarking (`2001:2::/48`), ORCHID (`2001:10::/28`, `2001:20::/28`), `3fff::/20`, `5f00::/16`, IPv4-compatible, and IPv4-mapped ranges.
- Redirects are re-validated per hop (max 5). Custom headers, cookies, `--token-file` credentials, and `307`/`308` POST bodies stay scoped to the exact initial origin.
- All `unsafe` FFI is confined to `crates/rc-native` behind runtime CPU checks on x86_64 (`AVX2 + FMA + POPCNT + BMI1 + BMI2`). Pure-Rust fallback builds (`--no-default-features`) produce byte-identical DOM distillation output. See [SECURITY.md](SECURITY.md).

</details>

## Benchmarks

`cargo run --release -- bench` runs the bundled synthetic 64 KiB EN/JA HTML micro-benchmark with alternating AB/BA trial order (pass `--trials N` to adjust trial count or `--json` for raw trial samples, medians, IQRs, backend label, and CPU capabilities).

### External reference snapshot (not bundled in-repo)

Historical comparison measured on AMD Ryzen 7 5700X (single thread, identical 66,010-byte EN/JA HTML) against the external `ghcr.io/firecrawl/firecrawl:latest` image (`16d94e5b`). The external Docker image and separate comparison harness are not bundled in this repository; only the RustCrawl micro-benchmark is directly reproduced by `rustcrawl bench`.

| Engine / Metric | Latency | Throughput | Footprint |
| --- | ---: | ---: | ---: |
| **RustCrawl** `HTML → MD + Meta + Links + JSON-LD` | **0.23 ms** | **4,391 /s** | **11.7 MiB** binary / **16.8 MiB** idle RSS |
| **RustCrawl** `Full Doc + Chunks + Hashes` | **0.27 ms** | **3,727 /s** | — |
| **RustCrawl** `DOM Distillation (distill_html)` | **0.21 ms** | **4,703 /s** | — |
| **Firecrawl** Go (`libhtml-to-markdown.so` + `postProcess`) | 9.68 ms | 103 /s | 1.16 GB API image |
| **Firecrawl** Turndown (`turndown@7.2.5` + `joplin-gfm`) | 22.87 ms | 44 /s | 300 MiB worker RSS |
| **Firecrawl** Full (`transformHtml` + meta + links + Go + post) | 36.45 ms | 27 /s | 78 MiB worker RSS (no DB/queue) |

RustCrawl cold-starts to `/health` in **6.3 ms** (`p50 = 0.40 ms`, `p99 = 0.49 ms`). Reproduce RustCrawl's synthetic micro-benchmark with `cargo run --release -- bench` (or `cargo run --release -- bench --json`).

<details>
<summary>Low-level kernel micro-benchmark snapshot (synthetic 64 KiB)</summary>

Example output captured on AMD Ryzen 7 5700X (v2026.12.29, 9 trials, alternating AB/BA); reproduce on your host with `cargo run --release -- bench --json`. Results vary with CPU, compiler flags, and whether native kernels are active.

| Kernel | Rust scalar | C11 / AVX2+FMA ASM | Speedup |
| --- | ---: | ---: | ---: |
| `find_byte` | 3.38 GB/s (19.40 µs) | 65.05 GB/s (1.01 µs) | 19.3× |
| `text_break` (`<`, `&`, `\0`) | 3.37 GB/s (19.43 µs) | 96.45 GB/s (0.68 µs) | 28.6× |
| `json_escape` | 1.69 GB/s (38.77 µs) | 61.99 GB/s (1.06 µs) | 36.7× |
| `xxh64` | 9.36 GB/s (7.05 µs) | 13.46 GB/s (4.90 µs) | 1.4× |
| `simhash64` | 0.09 GB/s (695.7 µs) | 0.77 GB/s (85.8 µs) | 8.1× |
| `strip_html` | 5,399 /s (185.2 µs) | 16,324 /s (61.3 µs) | 3.0× |
| `dot_f32` (768-dim) | 9.42 GB/s (0.652 µs) | 178.59 GB/s (0.034 µs) | 19.0× |

</details>

## RustXNG

Bidirectional integration over HTTP:

- **RustCrawl → RustXNG**: set `RUSTXNG_URL` for `/search`, `/v1/search`, and MCP `search_and_read` (forwards `full=1`, `max_results`, `mode`, `strategy`, `explain`, `include_evidence`, and returns `relevance_score`, `suggestions`, `corrections`, `answers`, `infoboxes`, `timings`, and `query_understanding`).
- **RustXNG → RustCrawl**: set `[fetch] provider = "rustcrawl"` (merged in [RustXNG/RustXNG#222](https://github.com/RustXNG/RustXNG/pull/222)).

## License

[AGPL-3.0-or-later](LICENSE) · [Security](SECURITY.md) · [Contributing](CONTRIBUTING.md) · [Issues](https://github.com/RustXNG/RustCrawl/issues)
