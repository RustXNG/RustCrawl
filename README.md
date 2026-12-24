<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/wordmark-dark.png">
    <img src="assets/wordmark-light.png" alt="RustCrawl" width="360">
  </picture>
</h1>

<p align="center">
  Single-pass web crawler and Markdown extractor in Rust, C11, and x86_64 AVX2 assembly. HTTP API, NDJSON/SSE streaming, and MCP in one binary.
</p>

<p align="center">
  <a href="README.ja.md">日本語</a> · <a href="README.ko.md">한국어</a> · <a href="#examples">Examples</a> · <a href="#mcp">MCP</a> · <a href="#install">Install</a> · <a href="#benchmarks">Benchmarks</a> · <a href="https://github.com/RustXNG/RustXNG">RustXNG</a>
</p>

```bash
cargo build --release
./target/release/rustcrawl serve
```

No Redis, Node.js, or headless browser is required for static pages. Binds to `http://127.0.0.1:8080` by default; see [Install](#install) for Docker and CLI usage.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/bench-dark.png">
    <img src="assets/bench-light.png" alt="Kernel throughput chart comparing C11/AVX2 ASM against Rust scalar across dot_f32, find_byte, text_break, and xxh64 on 64 KiB HTML." width="740">
  </picture>
</p>

## Examples

### Fetch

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
    "meta": {
      "title": "Tutorial | Tokio",
      "lang": "en",
      "status": 200
    },
    "links": ["https://tokio.rs/tokio/tutorial/spawning"],
    "xxh64": "4a1d0c9f7e22b813",
    "simhash64": "9102f4b8c3d7a651",
    "spa_hint": false,
    "parse_us": 196
  }
}
```

<details>
<summary><b>Crawl example</b> (<code>POST /crawl</code>, live NDJSON stream)</summary>

```bash
curl -sN http://127.0.0.1:8080/crawl \
  -H 'content-type: application/json' \
  -d '{"url":"https://example.com","pages":20,"depth":2,"stream":true}'
```

```json
{"outcome":"ok","depth":0,"elapsed_ms":42,"doc":{"url":"https://example.com/","content":"# Example Domain\n..."}}
{"outcome":"duplicate","url":"https://example.com/mirror","depth":1,"simhash64":"9102f4b8c3d7a651"}
{"outcome":"summary","summary":{"seed":"https://example.com/","discovered":12,"fetched":10,"duplicates":1,"errors":1,"truncated":false,"elapsed_ms":680}}
```

Omit `"stream": true` to run asynchronously and subscribe via `GET /runs/{id}/stream` (SSE).

</details>

<details>
<summary><b>Discover example</b> (<code>GET /discover</code>)</summary>

```bash
curl -sG 'http://127.0.0.1:8080/discover' \
  --data-urlencode 'url=https://example.com' -d filter=docs -d limit=100
```

Reads `robots.txt` sitemaps, XML/gzip sitemap indexes (decompression capped at 16 MiB), and seed-page links as fallback.

</details>

<details>
<summary><b>Watch example</b> (<code>POST /watch</code>, LCS line diff)</summary>

```bash
curl -s http://127.0.0.1:8080/watch \
  -H 'content-type: application/json' \
  -d '{"url":"https://example.com","only_main":true}'
```

```json
{
  "diff": {
    "url": "https://example.com/",
    "status": "changed",
    "previous_at": "2026-12-24T10:00:00Z",
    "recorded_at": "2026-12-24T11:00:00Z",
    "hamming_distance": 2,
    "diff": "+ Added line\n- Removed line"
  }
}
```

Pass `--watch-file watches.json` to persist snapshots atomically across restarts.

</details>

<details>
<summary><b>Search + Read example</b> (<code>POST /search</code> via RustXNG)</summary>

```bash
RUSTXNG_URL=http://127.0.0.1:29483 ./target/release/rustcrawl serve
```

```bash
curl -sN http://127.0.0.1:8080/search \
  -H 'content-type: application/json' \
  -d '{"query":"tokio runtime","limit":5,"fetch_content":true,"stream":true}'
```

Queries a running [RustXNG](https://github.com/RustXNG/RustXNG) instance and extracts Markdown from the top hits concurrently.

</details>

The JSON outputs above are illustrative shortened examples.

## MCP

Stdio configuration:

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

Five tools are exposed:

| Tool | Behavior |
| --- | --- |
| `fetch_page` | Single-pass Markdown, text, or full HTML extraction with metadata, links, and JSON-LD. |
| `discover_site` | URL discovery from `robots.txt` sitemaps, XML/gzip indexes, and seed links. |
| `crawl_site` | Priority-frontier crawl obeying `robots.txt`, `Crawl-delay`, and SimHash64 dedup. |
| `watch_page` | Snapshot comparison returning an LCS line diff keyed by `(url, only_main)`. |
| `search_and_read` | Metasearch via RustXNG with parallel Markdown extraction (available when `RUSTXNG_URL` is set). |

## Install

- **Source** (Rust 1.89+ and `clang` on Linux x86_64; other platforms fall back to safe Rust automatically):

  ```bash
  git clone https://github.com/RustXNG/RustCrawl.git
  cd RustCrawl
  cargo build --release
  ```

- **Docker**:

  ```bash
  docker build -t rustcrawl .
  docker run --rm -p 127.0.0.1:8080:8080 rustcrawl
  ```

Verify:

```bash
curl --fail http://127.0.0.1:8080/health
```

CLI subcommands: `serve`, `mcp`, `fetch`, `crawl`, `discover`, `watch`, `bench`.

## HTTP API

| Endpoint | Description |
| --- | --- |
| `GET` / `POST /fetch` | Single URL extraction (`mode`: `markdown`, `text`, or `full`) |
| `POST /batch` | Up to 256 URLs concurrently (NDJSON stream or async run) |
| `POST /crawl` | Priority-frontier crawl with SimHash64 dedup and path regex filters |
| `GET` / `POST /discover` | Sitemap and seed-link URL discovery |
| `POST /watch`, `GET /watches` | Change monitoring with LCS unified diffs |
| `POST /search` | RustXNG metasearch with optional parallel extraction |
| `GET /runs`, `GET` / `DELETE /runs/{id}` | List, paginate, or cancel async runs |
| `GET /runs/{id}/stream` | Live run events over SSE |
| `GET /health`, `GET /metrics` | Runtime capabilities and Prometheus counters |

<details>
<summary>Environment variables and safety limits</summary>

### Environment variables

- `RUSTCRAWL_TOKEN`: optional Bearer token required on API endpoints (constant-time check).
- `RUSTXNG_URL`: base URL of a RustXNG server for `/search` and MCP `search_and_read`.
- `RUSTXNG_TOKEN`: optional Bearer token forwarded to `RUSTXNG_URL`.

### Fetch and parser limits

- DNS-pinned public-address validation rejects non-HTTP(S) schemes, URL credentials, `localhost`, loopback, RFC 1918, CGNAT, link-local, ULA, documentation, NAT64, 6to4, IPv4-compatible (`::a.b.c.d`), and IPv4-mapped reserved ranges at URL parsing and DNS resolution time. Proxies are disabled on the public client.
- Redirects are re-validated per hop (max 5). Caller headers and conditional validators are sent on hop 0 only.
- Webhook requests validate destination addresses and strip `Host`, `Connection`, `Content-Length`, `Transfer-Encoding`, and signature headers.
- Response bodies, gzip sitemaps (16 MiB), async runs (64 MiB), tag attributes (256), and parser stack depth (512 frames) are bounded. All `unsafe` FFI is isolated in `crates/rc-native` behind runtime CPU feature checks (`AVX2 + FMA + POPCNT + BMI1 + BMI2`).

</details>

## Benchmarks

Measured on an AMD Ryzen 7 5700X (`--release`, 64 KiB mixed EN/JA HTML with headings, nested lists, fenced code, tables, links, and JSON-LD). Reproduce with:

```bash
cargo run --release -- bench
```

| Kernel / Pipeline | Rust scalar | C11 / AVX2+FMA ASM | Notes |
| --- | ---: | ---: | --- |
| `find_byte` | 2.62 GB/s (24.99 µs) | 60.28 GB/s (1.09 µs) | ~23x |
| `text_break` (`<`, `&`, `\0`) | 1.18 GB/s (55.61 µs) | 35.45 GB/s (1.85 µs) | ~30x |
| `ascii_lower` | 17.47 GB/s | 20.92 GB/s | ~1.2x |
| `xxh64` | 9.26 GB/s | 12.36 GB/s | ~1.3x |
| `strip_html` | 8,056 pages/s (124 µs) | 10,113 pages/s (99 µs) | ~1.3x |
| `HTML -> MD + Meta + Links + JSON-LD` | — | 3,395 pages/s (295 µs) | single pass, zero DOM |
| `Full Doc + Chunks + Hashes` | — | 1,270 pages/s (787 µs) | end to end |
| `dot_f32` (768-dim) | 11.59 GB/s (0.530 µs) | 132.02 GB/s (0.047 µs) | ~11x |

Throughput varies with CPU boost and background load. The C11 and AVX2 assembly kernels are checked in CI with AddressSanitizer and UndefinedBehaviorSanitizer.

## RustCrawl vs Firecrawl

Architectural comparison against self-hosted [Firecrawl](https://github.com/firecrawl/firecrawl) (from its published Docker Compose setup and docs; no unverified cross-system speed claims):

| | Firecrawl (self-hosted) | RustCrawl |
| --- | --- | --- |
| **Runtime & services** | `api` (Node.js) + `playwright-service` + `redis` + `rabbitmq` + `nuq-postgres` | Single `10.1 MiB` binary (Rust + C11 + AVX2 ASM) |
| **HTML → Markdown** | Node.js pipeline + optional native helper | Zero-DOM single-pass C11 + AVX2 ASM (`O(N)`, fixed stack) |
| **Crawl delivery** | Async job + polling / webhooks | Live NDJSON / SSE streaming + async runs + webhooks |
| **Near-dup suppression** | Not built into default crawl | Built-in SimHash64 (EN + CJK UTF-8 shingles) |
| **Change tracking** | Format option / monitor | Built-in LCS unified diff keyed by `(url, only_main)` |
| **Search backend** | Built-in search / external providers | Direct [RustXNG](https://github.com/RustXNG/RustXNG) metasearch bridge (`/search`) |
| **MCP server** | Separate HTTP / OAuth MCP server | Built-in zero-dependency `rustcrawl mcp` stdio server |
| **JS-rendered SPAs & LLM extract** | Built-in (Playwright + LLM JSON) | Planned / not yet built in (`spa_hint` detection only) |

Use Firecrawl when you need built-in headless browser rendering, managed anti-bot proxies, or LLM-driven schema extraction out of the box. Use RustCrawl when you want minimal self-hosted footprint, predictable single-pass throughput, live streaming, and tight RustXNG integration for static docs, sites, and agent pipelines.

## RustXNG

RustCrawl and [RustXNG](https://github.com/RustXNG/RustXNG) integrate in both directions over HTTP:

- **RustCrawl → RustXNG**: set `RUSTXNG_URL` to enable `/search` and MCP `search_and_read`.
- **RustXNG → RustCrawl**: configure `[fetch]` with `provider = "rustcrawl"` (see [RustXNG/RustXNG#222](https://github.com/RustXNG/RustXNG/pull/222)).

## License

[AGPL-3.0-or-later](LICENSE).

[Issues](https://github.com/RustXNG/RustCrawl/issues) · [RustXNG](https://github.com/RustXNG/RustXNG)
