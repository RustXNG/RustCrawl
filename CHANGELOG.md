# Changelog

## 2026.1228.0

### Performance (`rustcrawl`, `rustcrawl-engine`)
- Lazily initialize `AutoContext` HTTP clients, proxy clients, and SQLite cache so local-file `rustcrawl auto` invocations skip `/etc/ssl/certs` loading and database initialization
- Right-size Tokio runtimes for CLI subcommands (`current_thread` for single-target/local `auto` and one-shot commands; bounded worker threads for concurrent batches) and reduce tracing initialization overhead
- Defer native TLS root loading on plain HTTP direct requests, reuse browser header templates, move JSONL serialization outside the output sink lock, and overlap batch HTTP fetching with HTML-to-Markdown extraction

### Release Tooling
- Adopted `YYYY.MMDD.PATCH` CalVer format (`v2026.1228.0`) for same-day releases in `release.yml`, `docker.yml`, and `rustcrawl update`

## 2026.12.29

### Native Engine & Embedded JS Sandbox (`rustcrawl-native`)
- Added a flat-arena C11/SWAR/AVX2 DOM distillation engine (`distill_html`) with 7-way page classification, restore-on-regression pruning, native CSS selector engine, persistent thread-local small-string vocabulary cache, 512-slot SWAR tag lookup, O(1) close-tag rejection with depth bounds (512), and byte-identical pure-Rust portable fallback (`portable_dom.rs`)
- Added 4×32-byte AVX2 `find_html_delim`, `find_text_break`, and `find_json_escape` kernels alongside `scan_marks`, `weigh_utf8`, `word_count`, and AVX2 `simdutf8` UTF-8 validation (`vec_into_utf8`)
- Embedded QuickJS-NG (`js-sandbox` feature, enabled by default) with a self-contained C11 micro-DOM, virtual clock, ES module loader, ad/tracker skip list, `pthread_once` bytecode-cached prelude, and strict memory, DOM depth, CSS selector depth/step/length, and wall-clock timeout caps

### Adaptive 5-Tier Pipeline, Documents & Security (`rustcrawl-engine`)
- Added the unified 5-tier adaptive extraction pipeline (`pipeline.rs`): public site readers (X, Reddit, GitHub, YouTube, Wikipedia, Stack Exchange, Bluesky, HN, npm, JMA, NHK, e-Gov), HTTP with browser identity rotation and embedded SPA/JSON-LD/RSC/Next/Nuxt/frameset/feed recovery, embedded QuickJS-NG sandbox, pure-Rust Chrome CDP + shared Linux daemon, and archive/open-copy fallback
- Added pure-Rust PDF extraction (`pdf_native.rs`, including table reconstruction, empty-password RC4/AES-128 decryption, CJK/ToUnicode CMap, and scanned-page detection) and pure-Rust Office extraction (`office.rs` for DOCX with footnotes/endnotes, XLSX with GFM/TSV, and PPTX with speaker notes)
- Added LLM-oriented Markdown slicing (`slice.rs`: `--outline`, `--section`, BM25+phrase `--query`, `--tables` with structured JSON records, `--max-chars`, `--token-budget`, `--wrap-untrusted`, `--fields`) and bundled SQLite WAL caching (`cache.rs`) with `public_only` read/write isolation and symlink-safe `0700`/`0600` paths
- Added loopback DNS-pinning HTTP/`CONNECT` `EgressProxy` (`egress_proxy.rs`) for Chrome CDP and external SPA rendering (`--disable-quic` / non-proxied UDP disabled), plus strict origin scoping for custom headers, cookies, tokens, and 307/308 POST bodies across redirects
- Replaced regex hot paths in `embedded.rs` and `judge.rs` with linear `memchr`/`memmem` scanners, optimized `filter.rs`, `doc.rs` chunking, `crawl.rs` cancellation/redirect handling, and shutdown-safe `persist.rs` writes
- Hardened HTML sanitization, PDF/Office/CSS parsers, WebSocket frame limits, daemon protocol bounds, and cache/profile permissions

### CLI, Server, Firecrawl & MCP (`rustcrawl`)
- Added `rustcrawl auto`, `rustcrawl map`, and `rustcrawl daemon status|stop` subcommands with streaming NDJSON batch mode, checkpoint resume, atomic writes, typed exit codes (0–6), and AVX2-escaped JSON output
- Extended `/fetch`, `/health`, and MCP `fetch_page` / `watch_page` with adaptive tier/slicing options, strict remote-URL validation, conditional `304` handling, and cross-site Origin/Referer checks in no-auth loopback API mode
- Converted `main()` to synchronous startup (building a Tokio runtime only for async subcommands, using `current_thread` on single-core hosts), added `find_json_escape`/`scan_marks`/`weigh_utf8`/`word_count`/`distill_html` to `rustcrawl bench`, and updated `README.md`, `README.ja.md`, and `README.ko.md`

## 2026.12.28

### Native Engine & Performance (`rustcrawl-native`)
- Vectorized SimHash64 bit counting with carry-save adders and 4-wide same-length token hashing
- Added 32-byte SIMD block prose copying with whitespace folding and single-compare tag/attribute name end scanning
- Preserved byte-identical Markdown output with `v2026.12.27` while cutting full-pipeline latency by ~18% on the synthetic 64 KiB benchmark and ~26% across real-page fixtures

### Crawler & Document Pipeline (`rustcrawl-engine`)
- Added a zero-`Url::join` fast path in `doc.rs` for resolving already-normalized relative and absolute links (using `memchr`)

## 2026.12.27

### Native Engine & Performance (`rustcrawl-native`)
- Enabled the Markdown fast path inside table cells with upfront buffer reservation and inline `|` escaping, added contiguous non-whitespace run copying (`copy_run`), batched safe byte runs in URL/link/image emission, and replaced attribute-name branch loops with `ATTR_NAME_STOP_LUT`
- Added `-falign-functions=64` in `build.rs`, inlined `hamming64` in Rust, gated `ascii_lower_*` FFI on slices >= 64 bytes, added a `std::str::from_utf8` fast path in `buf_to_string`, and replaced per-token heap allocation in `scalar_simhash64` with a stack buffer
- Added a full-parity pure-Rust fallback module (`fallback.rs`) for non-native builds

### Crawler, Extraction & Resilience (`rustcrawl-engine`)
- Optimized `RunStore` and `WatchStore`: `Arc`-shared items and snapshots, lock-free size counting and LCS diffing, coalesced `spawn_blocking` persistence, and `RunStore::run_total()`
- Added a bounded 30s-TTL validated DNS cache in `PolicyResolver`, preallocated `read_capped` buffers from `content_length`, and moved valid UTF-8 bodies without copying in `decode_body`
- Sliced text bodies to the byte budget before copying and fence computation in `render_text_document`, reused tracked token counts in `chunk_markdown`, eliminated tracking-param and keyword allocations, and parsed sitemap URLs once
- Hardened fetch, crawl, watch, extraction, PDF, filter, and robots paths

### Server, CLI, Firecrawl & MCP (`rustcrawl`)
- Parallelized MCP HTTP JSON-RPC batches and Firecrawl `/v1/extract` (capped at 8 concurrent, preserving input order)
- Eliminated per-request `String` allocation on existing rate-limit buckets, throttled full-table `retain` sweeps, aligned no-token `--trust-proxy-headers` XFF hop selection, offloaded watch recording to `spawn_blocking`, and built NDJSON lines in a single buffer
- Hardened `rustcrawl update`, Docker release workflow, and benchmark harness

## 2026.12.26

### Native Engine & Performance (`rustcrawl-native`)
- Overhauled the C11 HTML-to-Markdown engine for structural fidelity: multi-line blockquotes, `<p>` inside list items, `<ol start="0">` and nested ordered-list indentation, table `<br>`/`<p>`/`colspan` and `|` escaping in inline code and links, card links (`<a><h2>...</h2></a>`), empty emphasis suppression, and edge-space normalization
- Added implicit end-tag handling (`p`, `li`, `td`, `tr`, `dd`, `dt`), fail-safe frame-stack overflow protection, HTML5 comment closers (`<!-->`, `--!>`), semantic block tags (`figure`, `figcaption`, `details`, `summary`, `caption`, `address`), and `<img data-src>` / `srcset` support
- Expanded boilerplate filtering in `only_main` mode with `<main><header>` preservation, ARIA landmark role filtering, and safelist-protected container class/id heuristics
- Expanded metadata extraction with `og:site_name`, `og:type`, `og:url`, `article:section`, `article:author`/`dc.creator`, and `twitter:*` fallbacks, plus expanded named HTML entities and Windows-1252 C1 numeric reference mapping
- Added `_Static_assert` and Rust `const` FFI ABI checks, full truncation flag propagation, and native-vs-scalar `strip_html` output and fingerprint parity
- Accelerated x86_64 AVX2/BMI2/FMA assembly kernels (64-byte unrolling with overlapping 32-byte tails, `rc_asm_find_prose_special`, 4-stripe `rc_asm_xxh64`, inline AVX2 scanning, and 4-vector 16-bit AVX2 SimHash) and added `aarch64` NEON implementations for scanning, lowercasing, SimHash, and vector dot/norm kernels

### Crawler, Extraction & Resilience (`rustcrawl-engine`)
- Replaced batch-barrier crawling with streaming `JoinSet` concurrency, deadline/cancellation-aware per-host `Crawl-delay`, canonical URL deduplication, and minimum-length SimHash gating
- Hardened `robots.txt` parsing (fail-closed wildcard step limit, no silent dropping of long/excess rules, RFC 9309 500 KiB prefix truncation, true LRU cache, single-flight concurrent fetches)
- Fixed XML sitemap parsing (`Event::GeneralRef` entity accumulation, direct-child `<loc>` scoping against `<image:loc>`, cycle prevention, gzip magic-byte detection, CDN cross-host sitemap support, and partial recovery on malformed XML)
- Fixed charset detection by removing the injected default `charset=utf-8` so `<meta charset="shift_jis">` / `EUC-JP` pages decode properly
- Added exponential backoff with jitter and RFC 7231 HTTP-date `Retry-After` handling, distinct `UnsupportedMedia` (HTTP 415) classification, RFC 4180 multi-line quoted CSV parsing with truncation reporting, oversized code-block and table chunk splitting, and UA-scoped `X-Robots-Tag` parsing
- Fixed multibyte UTF-8 panic in `filter.rs` and added compound class (`.a.b`), descendant (`nav ul`), and direct-child (`nav > ul`) CSS selector support
- Hardened SPA renderer and PDF extraction with pre-flight DNS IP validation, Unix process-group (`killpg`) cleanup, and bounded `pdftotext` stdin timeouts
- Hardened watch persistence (lock-free serialization, corrupt-store `.corrupt-<ts>` preservation, normalized cache keys for `304` revalidation) and stripped LLM `Authorization: Bearer` headers on cross-origin redirects

### Server, CLI, Firecrawl & MCP (`rustcrawl`)
- Added opt-in egress proxy (`--proxy` / `RUSTCRAWL_PROXY`), `--allow-private-proxy`, `--allow-cidr` (`RUSTCRAWL_ALLOWED_CIDRS`), and `--trust-proxy-headers` (`RUSTCRAWL_TRUST_PROXY_HEADERS`)
- Added per-IP failed-authentication rate limiting, RAII `RunFinishGuard` to prevent active-run slot leaks, global fetch semaphore enforcement for MCP endpoints, NDJSON disconnect cancellation, and accurate terminal SSE `total` counts
- Added Firecrawl object-form `formats` support with unsupported-format warnings, MCP ETag/Last-Modified retention, numeric CalVer comparison and `--from=` support in `rustcrawl update`, and 5-trial median/IQR benchmarking in `rustcrawl bench`
- Updated `quick-xml` to `0.43`, Docker builder image to `rust:1.100-bookworm`, and hardened CI and release publishing workflows

## 2026.12.24

- Zero-DOM single-pass HTML-to-Markdown engine (`rustcrawl-native`, C11 + x86_64 AVX2/FMA/POPCNT/BMI1/BMI2 with safe Rust fallback and ASan/UBSan CI)
- Crawling, SSRF-pinned DNS fetching, sitemap discovery, SimHash64 dedup, LCS watch diffing, PDF extraction (`pdftotext`), and conditional `304` revalidation (`rustcrawl-engine`)
- Linear-time `includeTags` / `excludeTags` HTML filtering and optional OpenAI-compatible `/v1/extract` LLM hook
- Streaming HTTP/NDJSON/SSE server, Firecrawl `/v1/*` adapter, stdio MCP server, multi-key SHA-256 auth, sliding-window rate limiting, and atomic `0600` run persistence (`rustcrawl`)
- Bidirectional RustXNG integration (`RUSTXNG_URL` for `/search`, `/v1/search`, and MCP `search_and_read`)
- Optional SPA renderer hook (`tools/renderer.mjs`) with IPv4/IPv6 SSRF blocking
- CalVer release workflow, `rustcrawl update` with `SHA256SUMS` verification, and GHCR Docker workflow
- Published `rustcrawl`, `rustcrawl-engine`, and `rustcrawl-native` to crates.io
