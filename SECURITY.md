# Security

## Private reporting

Report vulnerabilities through [GitHub private vulnerability reporting](https://github.com/RustXNG/RustCrawl/security/advisories/new), not a public Issue.
Include the commit SHA or release, configuration, minimal reproduction, and expected impact without real credentials or private data.

## Boundaries and defaults

- Public HTTP fetches validate URLs and DNS-resolved addresses (DNS-pinned) and reject non-HTTP(S) schemes, URL credentials, `localhost`, loopback, RFC 1918, CGNAT, link-local, ULA, documentation, NAT64, 6to4, IPv4-compatible (`::a.b.c.d`), and IPv4-mapped reserved ranges. Egress proxies are disabled by default; opt-in `--proxy` (`RUSTCRAWL_PROXY`) still enforces SSRF checks unless `--allow-private-proxy` (`RUSTCRAWL_ALLOW_PRIVATE_PROXY`) delegates destination IP validation to the proxy. `--allow-cidr` (`RUSTCRAWL_ALLOWED_CIDRS`) explicitly carves out allowed target CIDRs.
- Redirects are re-validated per hop (max 5). Caller headers and conditional validators are sent on hop 0 only.
- Webhook requests validate destination addresses and strip `Host`, `Connection`, `Content-Length`, `Transfer-Encoding`, and signature headers.
- Response bodies, gzip sitemaps (16 MiB), async run storage (16 MiB/run, 128 MiB total), watches (1,024), MCP input lines (4 MiB), tag attributes (256), and parser stack depth (512) are bounded.
- Rate-limit bucketing ignores `X-Forwarded-For` by default; enable `--trust-proxy-headers` (`RUSTCRAWL_TRUST_PROXY_HEADERS`) only behind a trusted reverse proxy that strips/overwrites client-supplied forwarding headers.
- All `unsafe` FFI is isolated in `crates/rc-native` behind runtime CPU feature checks on x86_64 (`AVX2 + FMA + POPCNT + BMI1 + BMI2`). aarch64 builds run the same C11 engine with portable scan kernels; other targets use a safe Rust fallback.
- Bind local instances to `127.0.0.1` and configure `RUSTCRAWL_TOKEN` before exposing the HTTP server beyond loopback. Application-level checks do not replace OS or network egress restrictions.

## Dependency checks

```bash
cargo install cargo-audit cargo-deny --locked
cargo audit
cargo deny --locked check
```
