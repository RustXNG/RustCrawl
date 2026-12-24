<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/wordmark-dark.png">
    <img src="assets/wordmark-light.png" alt="RustCrawl" width="360">
  </picture>
</h1>

<p align="center">
  Rust, C11, x86_64 AVX2 어셈블리로 만든 단일 패스 웹 크롤러 및 Markdown 추출기. 단일 바이너리로 HTTP API, NDJSON/SSE 스트리밍, MCP를 제공합니다.
</p>

<p align="center">
  <a href="README.md">English</a> · <a href="README.ja.md">日本語</a> · <a href="#사용-예">사용 예</a> · <a href="#mcp">MCP</a> · <a href="#설치">설치</a> · <a href="#벤치마크">벤치마크</a> · <a href="https://github.com/RustXNG/RustXNG">RustXNG</a>
</p>

```bash
cargo build --release
./target/release/rustcrawl serve
```

정적 페이지라면 Redis, Node.js, 헤드리스 브라우저가 필요하지 않습니다. 기본적으로 `http://127.0.0.1:8080`에 바인딩됩니다. Docker 및 CLI 사용법은 [설치](#설치)를 참고하세요.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/bench-dark.png">
    <img src="assets/bench-light.png" alt="64 KiB HTML 기준 dot_f32, find_byte, text_break, xxh64의 C11/AVX2 ASM과 Rust 스칼라 처리량 비교 차트" width="740">
  </picture>
</p>

## 사용 예

### 단일 페이지 가져오기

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
<summary><b>크롤링 예</b> (<code>POST /crawl</code>, 실시간 NDJSON 스트림)</summary>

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

`"stream": true`를 생략하면 비동기로 실행되며 `GET /runs/{id}/stream`(SSE)으로 구독할 수 있습니다.

</details>

<details>
<summary><b>사이트 탐색 예</b> (<code>GET /discover</code>)</summary>

```bash
curl -sG 'http://127.0.0.1:8080/discover' \
  --data-urlencode 'url=https://example.com' -d filter=docs -d limit=100
```

`robots.txt` 사이트맵, XML/gzip 사이트맵 인덱스(압축 해제 상한 16 MiB), 폴백으로 시드 페이지 링크를 읽습니다.

</details>

<details>
<summary><b>변경 감지 예</b> (<code>POST /watch</code>, LCS 줄 단위 diff)</summary>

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

`--watch-file watches.json`을 지정하면 재시작 후에도 스냅샷을 원자적으로 유지합니다.

</details>

<details>
<summary><b>검색 + 읽기 예</b> (<code>POST /search</code>, RustXNG 연동)</summary>

```bash
RUSTXNG_URL=http://127.0.0.1:29483 ./target/release/rustcrawl serve
```

```bash
curl -sN http://127.0.0.1:8080/search \
  -H 'content-type: application/json' \
  -d '{"query":"tokio runtime","limit":5,"fetch_content":true,"stream":true}'
```

실행 중인 [RustXNG](https://github.com/RustXNG/RustXNG)에 질의하고 상위 결과에서 Markdown을 병렬로 추출합니다.

</details>

위 JSON 출력은 설명을 위해 줄인 예시입니다.

## MCP

stdio 설정:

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

제공하는 5가지 도구:

| 도구 | 동작 |
| --- | --- |
| `fetch_page` | 메타데이터, 링크, JSON-LD를 포함한 단일 패스 추출 (Markdown / 텍스트 / HTML) |
| `discover_site` | `robots.txt`, XML/gzip 사이트맵, 시드 링크 기반 URL 탐색 |
| `crawl_site` | `robots.txt`, `Crawl-delay`, SimHash64 중복 제거를 따르는 우선순위 크롤링 |
| `watch_page` | `(url, only_main)` 기준 스냅샷 비교 및 LCS 줄 단위 diff 반환 |
| `search_and_read` | RustXNG 메타 검색과 병렬 Markdown 추출 (`RUSTXNG_URL` 설정 시 활성) |

## 설치

- **소스 빌드** (Rust 1.89+, Linux x86_64에서는 `clang`; 다른 플랫폼은 안전한 Rust 구현으로 자동 폴백):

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

동작 확인:

```bash
curl --fail http://127.0.0.1:8080/health
```

CLI 서브커맨드: `serve`, `mcp`, `fetch`, `crawl`, `discover`, `watch`, `bench`.

## HTTP API

| 엔드포인트 | 설명 |
| --- | --- |
| `GET` / `POST /fetch` | 단일 URL 추출 (`mode`: `markdown`, `text`, `full`) |
| `POST /batch` | 최대 256개 URL 병렬 처리 (NDJSON 스트림 또는 비동기 실행) |
| `POST /crawl` | 우선순위 프론티어 크롤링 (SimHash64 중복 제거, 경로 정규식 필터) |
| `GET` / `POST /discover` | 사이트맵 및 시드 링크 URL 탐색 |
| `POST /watch`, `GET /watches` | LCS 통합 diff 기반 변경 감지 |
| `POST /search` | RustXNG 메타 검색 및 선택적 병렬 추출 |
| `GET /runs`, `GET` / `DELETE /runs/{id}` | 비동기 실행 목록, 조회, 취소 |
| `GET /runs/{id}/stream` | SSE 실시간 실행 이벤트 스트림 |
| `GET /health`, `GET /metrics` | 런타임 정보 및 Prometheus 카운터 |

<details>
<summary>환경 변수 및 안전 제한</summary>

### 환경 변수

- `RUSTCRAWL_TOKEN`: API 엔드포인트용 선택적 Bearer 토큰 (상수 시간 비교)
- `RUSTXNG_URL`: `/search` 및 MCP `search_and_read`용 RustXNG 기본 URL
- `RUSTXNG_TOKEN`: `RUSTXNG_URL`로 전달할 선택적 Bearer 토큰

### 가져오기 및 파서 제한

- URL 파싱과 DNS 해석 두 단계에서 공개 주소를 검증(DNS 고정)해 HTTP(S) 외 스킴, URL 자격 증명, `localhost`, 루프백, RFC 1918, CGNAT, 링크 로컬, ULA, 문서용, NAT64, 6to4, IPv4 호환(`::a.b.c.d`), IPv4 매핑 예약 범위를 차단합니다. 공개 클라이언트에서는 프록시를 비활성화합니다.
- 리다이렉트는 홉마다 재검증합니다(최대 5회). 호출자 헤더와 조건부 헤더는 홉 0에만 전송합니다.
- 웹훅 요청도 대상 주소를 검증하고 `Host`, `Connection`, `Content-Length`, `Transfer-Encoding`, 서명 헤더를 제거합니다.
- 응답 본문, gzip 사이트맵(16 MiB), 비동기 작업 보존량(64 MiB), 태그 속성 수(256), 파서 스택 깊이(512)에 상한을 둡니다. `unsafe` FFI는 `crates/rc-native`에 격리하고 런타임 CPU 기능 검사(`AVX2 + FMA + POPCNT + BMI1 + BMI2`)로 보호합니다.

</details>

## 벤치마크

AMD Ryzen 7 5700X에서 측정했습니다 (`--release`, 제목, 중첩 목록, 코드 블록, 표, 링크, JSON-LD가 포함된 64 KiB 영문/일본어 혼합 HTML). 재현 명령:

```bash
cargo run --release -- bench
```

| 커널 / 파이프라인 | Rust 스칼라 | C11 / AVX2+FMA ASM | 비고 |
| --- | ---: | ---: | --- |
| `find_byte` | 2.62 GB/s (24.99 µs) | 60.28 GB/s (1.09 µs) | ~23x |
| `text_break` (`<`, `&`, `\0`) | 1.18 GB/s (55.61 µs) | 35.45 GB/s (1.85 µs) | ~30x |
| `ascii_lower` | 17.47 GB/s | 20.92 GB/s | ~1.2x |
| `xxh64` | 9.26 GB/s | 12.36 GB/s | ~1.3x |
| `strip_html` | 8,056 pages/s (124 µs) | 10,113 pages/s (99 µs) | ~1.3x |
| `HTML -> MD + Meta + Links + JSON-LD` | — | 3,395 pages/s (295 µs) | 단일 패스, DOM 없음 |
| `Full Doc + Chunks + Hashes` | — | 1,270 pages/s (787 µs) | E2E |
| `dot_f32` (768-dim) | 11.59 GB/s (0.530 µs) | 132.02 GB/s (0.047 µs) | ~11x |

수치는 CPU 부스트와 백그라운드 부하에 따라 달라집니다. C11 및 AVX2 어셈블리 커널은 CI에서 AddressSanitizer와 UndefinedBehaviorSanitizer로 검사합니다.

## RustCrawl vs Firecrawl

셀프 호스팅 [Firecrawl](https://github.com/firecrawl/firecrawl)과의 아키텍처 비교입니다 (공개된 Docker Compose 구성 및 문서 기준이며, 검증되지 않은 속도 비교 수치는 포함하지 않습니다).

| | Firecrawl (셀프 호스팅) | RustCrawl |
| --- | --- | --- |
| **런타임 및 서비스** | `api` (Node.js) + `playwright-service` + `redis` + `rabbitmq` + `nuq-postgres` | 단일 `10.1 MiB` 바이너리 (Rust + C11 + AVX2 ASM) |
| **HTML → Markdown** | Node.js 파이프라인 + 선택적 네이티브 보조 | DOM 없는 단일 패스 C11 + AVX2 ASM (`O(N)`, 고정 스택) |
| **크롤링 전달** | 비동기 작업 + 폴링 / 웹훅 | 실시간 NDJSON / SSE 스트리밍 + 비동기 실행 + 웹훅 |
| **유사 중복 억제** | 기본 크롤링에 미내장 | SimHash64 내장 (영문 + CJK UTF-8 슁글) |
| **변경 추적** | 포맷 옵션 / 모니터 | `(url, only_main)` 기준 LCS 통합 diff 내장 |
| **검색 연동** | 내장 검색 / 외부 제공자 | [RustXNG](https://github.com/RustXNG/RustXNG) 메타 검색 직결 (`/search`) |
| **MCP 서버** | 별도 HTTP / OAuth MCP 서버 | 의존성 없는 `rustcrawl mcp` (stdio) 내장 |
| **JS 렌더링 / LLM 추출** | 내장 (Playwright + LLM JSON) | 계획 중 / 미내장 (`spa_hint` 감지만 지원) |

헤드리스 브라우저 렌더링, 안티봇 프록시, LLM 스키마 추출이 바로 필요하면 Firecrawl이 적합합니다. 정적 문서 및 사이트 수집, 실시간 스트리밍, RustXNG 연동을 최소 구성으로 운영하려면 RustCrawl이 적합합니다.

## RustXNG

RustCrawl과 [RustXNG](https://github.com/RustXNG/RustXNG)는 HTTP로 양방향 연동됩니다.

- **RustCrawl → RustXNG**: `RUSTXNG_URL`을 설정하면 `/search`와 MCP `search_and_read`가 활성화됩니다.
- **RustXNG → RustCrawl**: `[fetch]`에 `provider = "rustcrawl"`을 설정합니다 ([RustXNG/RustXNG#222](https://github.com/RustXNG/RustXNG/pull/222)).

## 라이선스

[AGPL-3.0-or-later](LICENSE)

[Issues](https://github.com/RustXNG/RustCrawl/issues) · [RustXNG](https://github.com/RustXNG/RustXNG)
