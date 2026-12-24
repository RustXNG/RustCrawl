# Changelog

## 2026.12.24

- Zero-DOM single-pass HTML-to-Markdown engine (`rustcrawl-native`, C11 + x86_64 AVX2/FMA/POPCNT/BMI1/BMI2 with safe Rust fallback and ASan/UBSan CI)
- Crawling, SSRF-pinned DNS fetching, sitemap discovery, SimHash64 dedup, LCS watch diffing, PDF extraction (`pdftotext`), and conditional `304` revalidation (`rustcrawl-engine`)
- Linear-time `includeTags` / `excludeTags` HTML filtering and optional OpenAI-compatible `/v1/extract` LLM hook
- Streaming HTTP/NDJSON/SSE server, Firecrawl `/v1/*` adapter, stdio MCP server, multi-key SHA-256 auth, sliding-window rate limiting, and atomic `0600` run persistence (`rustcrawl`)
- Bidirectional RustXNG integration (`RUSTXNG_URL` for `/search`, `/v1/search`, and MCP `search_and_read`)
- Optional SPA renderer hook (`tools/renderer.mjs`) with IPv4/IPv6 SSRF blocking
- CalVer release workflow, `rustcrawl update` with `SHA256SUMS` verification, and GHCR Docker workflow
- Published `rustcrawl`, `rustcrawl-engine`, and `rustcrawl-native` to crates.io
