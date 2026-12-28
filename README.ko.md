<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/wordmark-dark.png">
    <img src="assets/wordmark-light.png" alt="RustCrawl" width="360">
  </picture>
</h1>

<p align="center">
  Rust, C11, x86_64 AVX2 어셈블리 기반 5계층 적응형 웹 크롤러 및 콘텐츠 추출기. 단일 바이너리로 <code>auto</code>/<code>map</code>/<code>daemon</code> CLI, 내장 QuickJS-NG 샌드박스, 네이티브 PDF/Office 파싱, 순수 Rust Chrome CDP, HTTP API, NDJSON/SSE 스트리밍, Firecrawl <code>/v1/*</code> 호환, MCP를 제공합니다.
</p>

<p align="center">
  <a href="README.md">English</a> · <a href="README.ja.md">日本語</a> · <a href="#사용-예">사용 예</a> · <a href="#firecrawl-마이그레이션">마이그레이션</a> · <a href="#벤치마크">벤치마크</a> · <a href="#설치">설치</a> · <a href="https://github.com/RustXNG/RustXNG">RustXNG</a>
</p>

```bash
cargo install rustcrawl --locked
rustcrawl auto https://tokio.rs/tokio/tutorial --outline
rustcrawl serve
```

정적 페이지, SPA(내장 QuickJS-NG), PDF, Office 문서(`docx`/`xlsx`/`pptx`)를 Redis나 Node.js 없이 바로 처리하며, 전체 브라우저가 필요한 경우에만 Chrome CDP로 에스컬레이션합니다. `rustcrawl serve`의 기본 바인드 주소는 `http://127.0.0.1:8080`입니다.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/bench-dark.png">
    <img src="assets/bench-light.png" alt="64 KiB HTML → Markdown 처리량 비교: RustCrawl 4,903 pages/sec vs Firecrawl 공식 이미지 27~103 pages/sec" width="740">
  </picture>
</p>

## 사용 예

### 적응형 CLI (`auto`, `map`, `daemon`)

```bash
# 5계층 적응 추출: 사이트 리더 -> HTTP/임베디드/PDF/Office -> QuickJS-NG -> Chrome CDP -> 아카이브
rustcrawl auto https://tokio.rs/tokio/tutorial
rustcrawl auto https://tokio.rs/tokio/tutorial --outline
rustcrawl auto https://tokio.rs/tokio/tutorial --section "Spawning" --wrap-untrusted
rustcrawl auto https://tokio.rs/tokio/tutorial --query "spawn join handle" --token-budget 1000
rustcrawl auto ./report.pdf --tables --json
rustcrawl auto ./spec.docx --md

# 체크포인트 재개 지원 병렬 NDJSON 배치 수집
cat urls.txt | rustcrawl auto --stdin --concurrency 8 --checkpoint done.jsonl

# 사이트 URL 열거 및 Linux 공유 Chrome 데몬 관리
rustcrawl map https://tokio.rs --limit 100 --json
rustcrawl daemon status
```

### 단일 페이지 가져오기 (HTTP API)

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
<summary><b>크롤링</b> (<code>POST /crawl</code>, NDJSON)</summary>

```bash
curl -sN http://127.0.0.1:8080/crawl \
  -H 'content-type: application/json' \
  -d '{"url":"https://example.com","pages":20,"depth":2,"stream":true}'
```

`"stream": true`를 생략하면 비동기로 실행되며 `GET /runs/{id}/stream`(SSE)으로 구독할 수 있습니다.

</details>

<details>
<summary><b>사이트 탐색</b> (<code>GET /discover</code>)</summary>

```bash
curl -sG 'http://127.0.0.1:8080/discover' \
  --data-urlencode 'url=https://example.com' -d filter=docs -d limit=100
```

</details>

<details>
<summary><b>변경 감지</b> (<code>POST /watch</code>, LCS diff)</summary>

```bash
curl -s http://127.0.0.1:8080/watch \
  -H 'content-type: application/json' \
  -d '{"url":"https://example.com","only_main":true}'
```

`--watch-file watches.json`을 지정하면 스냅샷을 원자적으로 저장합니다 (`0600`).

</details>

<details>
<summary><b>검색 + 읽기</b> (<code>POST /search</code>, RustXNG 연동)</summary>

```bash
RUSTXNG_URL=http://127.0.0.1:29483 ./target/release/rustcrawl serve
```

```bash
curl -sN http://127.0.0.1:8080/search \
  -H 'content-type: application/json' \
  -d '{"query":"tokio runtime","limit":5,"search_mode":"hybrid","explain":true,"fetch_content":true,"stream":true}'
```

</details>

## Firecrawl 마이그레이션

기존 클라이언트의 대상 URL을 `http://127.0.0.1:8080`으로 바꾸면 바로 동작합니다. 모든 `/v1/*` 경로가 동일한 엔진, 인증, SSRF 보호를 사용합니다.

| Firecrawl 엔드포인트 | RustCrawl 백엔드 | 비고 |
| --- | --- | --- |
| `POST /v1/scrape` | `/fetch` | `markdown`, `html`, `rawHtml`, `links`, `includeTags`, `excludeTags`, `changeTracking` (LCS diff) 지원 |
| `POST /v1/batch/scrape`, `GET`/`DELETE /{id}` | `/batch`, `/runs/{id}` | 페이지네이션 및 취소 지원 비동기 실행 |
| `POST /v1/crawl`, `GET`/`DELETE /{id}` | `/crawl`, `/runs/{id}` | 우선순위 탐색, `Crawl-delay`, SimHash64 중복 제거 |
| `POST /v1/map` | `/discover` | `robots.txt`, gzip XML 사이트맵, 시드 링크 |
| `POST /v1/search` | `/search` | RustXNG (`RUSTXNG_URL`) 기반, `tbs` 및 `scrapeOptions` 지원 |
| `POST /v1/extract` | `/fetch` | 기본은 JSON-LD / 메타데이터 추출, `RUSTCRAWL_LLM_URL` 설정 시 OpenAI 호환 LLM 추출 (미설정 `prompt`는 `501`) |

`actions`, `waitFor`, `screenshot`은 헤드리스 브라우저가 없어 `warning`을 반환합니다. SPA 페이지에서는 `metadata.spaHint = true`를 설정합니다 (`RUSTCRAWL_RENDERER_CMD="node tools/renderer.mjs"`로 재렌더링 가능).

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

| 도구 | 동작 |
| --- | --- |
| `fetch_page` | 메타데이터, 링크, JSON-LD 포함 Markdown / 텍스트 / HTML 추출 |
| `discover_site` | 사이트맵 및 시드 링크 URL 열거 |
| `crawl_site` | `robots.txt`, `Crawl-delay`, SimHash64 중복 제거 준수 크롤링 |
| `watch_page` | URL·추출 설정·사용자 지정 헤더 기준 LCS 줄 단위 diff |
| `search_and_read` | RustXNG 메타 검색과 병렬 Markdown 추출 |

## 설치

- **crates.io** (Rust 1.89+, Linux x86_64/aarch64 및 Apple silicon은 `clang` 필요; 그 외 환경이나 `--no-default-features`는 바이트 일치 순수 Rust 폴백을 사용):

  ```bash
  cargo install rustcrawl --locked
  ```

- **Docker (GHCR)**:

  ```bash
  docker run --rm -p 127.0.0.1:8080:8080 ghcr.io/rustxng/rustcrawl:latest
  ```

  *(최소 런타임 이미지이므로 `pdftotext` 및 `tools/renderer.mjs`용 Node/Playwright는 포함되지 않습니다.)*

- **소스**:

  ```bash
  git clone https://github.com/RustXNG/RustCrawl.git
  cd RustCrawl
  cargo build --release --locked
  ```

CLI 서브커맨드: `auto`, `map`, `daemon`, `serve`, `mcp`, `fetch`, `crawl`, `discover`, `watch`, `update`, `bench`.

업데이트: `rustcrawl update` (GitHub Release + `SHA256SUMS` 검증 필수) 또는 `rustcrawl update --from <repo-dir>`.

## HTTP API

| 엔드포인트 | 설명 |
| --- | --- |
| `GET` / `POST /fetch` | 단일 URL (`mode`: `markdown`, `text`, `full`) |
| `POST /batch` | 최대 256 URL (NDJSON / 비동기 실행) |
| `POST /crawl` | SimHash64 중복 제거 및 정규식 필터 크롤링 |
| `GET` / `POST /discover` | 사이트맵 및 시드 링크 탐색 |
| `POST /watch`, `GET /watches` | LCS diff 변경 감지 |
| `POST /search` | RustXNG 연동 (`full=1`, `relevance_score`, `search_mode`, `explain`, `include_evidence`) |
| `GET /runs`, `GET` / `DELETE /runs/{id}` | 목록, 페이지네이션, 취소 (동시 32개, 전체 128 MiB 상한) |
| `GET /runs/{id}/stream` | SSE 스트림 (완료 시 종료, 지연 시 `lagged` 이벤트) |
| `POST /mcp` | Streamable HTTP MCP 엔드포인트 (`rustcrawl mcp` stdio와 동일 도구) |
| `GET /health`, `GET /metrics` | 런타임 정보 및 Prometheus 카운터 |

<details>
<summary>환경 변수 및 보안 제한</summary>

- `RUSTCRAWL_TOKEN` / `RUSTCRAWL_KEYS`: 선택적 Bearer API 키 (단일 또는 쉼표 구분, SHA-256 상수 시간 비교). 미설정 시 DNS 리바인딩 방지를 위해 루프백 또는 바인드 주소 `Host` 헤더만 허용합니다.
- `RUSTCRAWL_RATE_LIMIT`: 선택적 요청 제한 (키 / IP당 분당 요청 수, 초과 시 `429` + `Retry-After`).
- `RUSTCRAWL_TRUST_PROXY_HEADERS` / `--trust-proxy-headers`: `X-Forwarded-For` 기반 요청 제한 버킷 활성화 (신뢰할 수 있는 리버스 프록시 뒤에서만 사용).
- `RUSTCRAWL_PROXY` / `--proxy`, `RUSTCRAWL_ALLOW_PRIVATE_PROXY` / `--allow-private-proxy`, `RUSTCRAWL_ALLOWED_CIDRS` / `--allow-cidr`: 선택적 송신 프록시 및 허용 대상 CIDR 설정.
- `RUSTCRAWL_RUNS_FILE`: 완료된 비동기 작업 기록을 원자적으로 저장할 선택적 경로 (`0600`). `/crawl`, `/batch`, `/v1/crawl`, `/v1/batch/scrape`는 `x-rustcrawl-sig: sha256=…` HMAC 서명 `webhook` 필드도 지원합니다.
- `RUSTCRAWL_LLM_URL` / `RUSTCRAWL_LLM_KEY` / `RUSTCRAWL_LLM_MODEL`: `/v1/extract`용 선택적 OpenAI 호환 엔드포인트.
- `RUSTXNG_URL`: `/search`, `/v1/search`, MCP `search_and_read`용 주소 (전용 클라이언트로 내부 호스트명을 해석하고 결과 URL 수집은 SSRF 고정 클라이언트 사용).
- `RUSTXNG_TOKEN`: `RUSTXNG_URL`에 전달할 선택적 Bearer 토큰.
- `RUSTCRAWL_RENDERER_CMD`: `spa_hint = true` 페이지를 재렌더링할 선택적 실행 파일 (셸 미사용, `argv[1]`로 URL 전달. 기본 스크립트: `tools/renderer.mjs`).
- PDF 응답(`application/pdf`, `%PDF-`)은 `pdftotext` 설치 시 자동 추출 (15초, 4 MiB 상한).
- `/watch` 및 `changeTracking` `/v1/scrape`는 `ETag` / `Last-Modified`를 저장해 `304` 조건부 재검증을 수행합니다.
- DNS 고정 SSRF 보호로 비 HTTP(S), 자격 증명 URL, `localhost`, 루프백, RFC 1918, CGNAT, 링크 로컬, ULA, 문서용, NAT64 (`64:ff9b::/96`, `64:ff9b:1::/48`), SIIT, 6to4, ORCHIDv2, `3fff::/20`, `5f00::/16`, IPv4 호환/매핑 범위를 차단합니다.
- 리다이렉트는 최대 5회 홉별 재검증. 사용자/조건부 헤더는 홉 0에만 전송하며 hop-by-hop 헤더를 제거합니다.
- `robots.txt`는 검증된 리다이렉트를 최대 5회 추적하고 규칙/패턴/스텝을 제한하며, 5xx 및 도달 불가 시 fail-closed로 동작합니다.
- CSV(128열), JSON 정렬(64 KiB 기준), gzip 사이트맵(16 MiB), MCP 입력 행(4 MiB), 실행(16 MiB/건, 전체 128 MiB), watch(1,024건), 속성(256), 파서 깊이(512)에 상한을 둡니다.
- `unsafe` FFI는 `crates/rc-native`에 격리하고 x86_64에서 런타임 CPU 검사(`AVX2 + FMA + POPCNT + BMI1 + BMI2`)로 보호합니다. [SECURITY.md](SECURITY.md) 참고.

</details>

## 벤치마크

AMD Ryzen 7 5700X 단일 스레드, 동일 66,010바이트 영문/일본어 HTML 기준 공식 `ghcr.io/firecrawl/firecrawl:latest` (`16d94e5b`) 실측 비교:

| 엔진 / 항목 | 지연 시간 | 처리량 | 크기 / RSS |
| --- | ---: | ---: | ---: |
| **RustCrawl** `HTML → MD + Meta + Links + JSON-LD` | **0.20 ms** | **4,903 /s** | **10.6 MiB** 바이너리 / **13.4 MiB** RSS |
| **RustCrawl** `Full Doc + Chunks + Hashes` | **0.63 ms** | **1,593 /s** | — |
| **Firecrawl** Go (`libhtml-to-markdown.so` + `postProcess`) | 9.68 ms | 103 /s | 1.16 GB API 이미지 |
| **Firecrawl** Turndown (`turndown@7.2.5` + `joplin-gfm`) | 22.87 ms | 44 /s | 300 MiB RSS |
| **Firecrawl** Full (`transformHtml` + meta + links + Go + post) | 36.45 ms | 27 /s | 78 MiB RSS (DB/큐 제외) |

RustCrawl `/health` 기동 시간은 **6.6 ms** (`p50 = 0.19 ms`, `p99 = 0.30 ms`)입니다. `cargo run --release -- bench`로 재현할 수 있습니다.

<details>
<summary>저수준 커널 마이크로 벤치마크 (64 KiB)</summary>

| 커널 | Rust 스칼라 | C11 / AVX2+FMA ASM | 배율 |
| --- | ---: | ---: | ---: |
| `find_byte` | 4.05 GB/s (16.16 µs) | 68.10 GB/s (0.96 µs) | 16.8× |
| `text_break` (`<`, `&`, `\0`) | 3.87 GB/s (16.95 µs) | 50.77 GB/s (1.29 µs) | 13.1× |
| `xxh64` | 12.15 GB/s (5.43 µs) | 16.89 GB/s (3.91 µs) | 1.4× |
| `strip_html` | 10,481 /s (95.4 µs) | 13,206 /s (75.7 µs) | 1.3× |
| `dot_f32` (768-dim) | 12.07 GB/s (0.509 µs) | 214.05 GB/s (0.029 µs) | 17.7× |

</details>

## RustXNG

HTTP 기반 양방향 연동:

- **RustCrawl → RustXNG**: `RUSTXNG_URL` 설정 시 `/search`, `/v1/search`, MCP `search_and_read` 활성 (`full=1`, `max_results`, `mode`, `strategy`, `explain`, `include_evidence` 전달 및 `relevance_score`, `suggestions`, `corrections`, `answers`, `infoboxes`, `timings`, `query_understanding` 반환).
- **RustXNG → RustCrawl**: `[fetch]`에 `provider = "rustcrawl"` 설정 ([RustXNG/RustXNG#222](https://github.com/RustXNG/RustXNG/pull/222) 머지 완료).

## 라이선스

[AGPL-3.0-or-later](LICENSE) · [Security](SECURITY.md) · [Contributing](CONTRIBUTING.md) · [Issues](https://github.com/RustXNG/RustCrawl/issues)
