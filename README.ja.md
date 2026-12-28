<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/wordmark-dark.png">
    <img src="assets/wordmark-light.png" alt="RustCrawl" width="360">
  </picture>
</h1>

<p align="center">
  Rust・C11・x86_64 AVX2 アセンブリによる 5 層適応型 Web クローラー / コンテンツ抽出器。単一バイナリで <code>auto</code>/<code>map</code>/<code>daemon</code> CLI、組込 QuickJS-NG サンドボックス、ネイティブ PDF/Office 解析、純 Rust Chrome CDP、HTTP API、NDJSON/SSE 配信、Firecrawl <code>/v1/*</code> 互換、MCP を提供します。
</p>

<p align="center">
  <a href="README.md">English</a> · <a href="README.ko.md">한국어</a> · <a href="#使用例">使用例</a> · <a href="#firecrawl-移行">移行</a> · <a href="#ベンチマーク">ベンチマーク</a> · <a href="#インストール">インストール</a> · <a href="https://github.com/RustXNG/RustXNG">RustXNG</a>
</p>

```bash
cargo install rustcrawl --locked
rustcrawl auto https://tokio.rs/tokio/tutorial --outline
rustcrawl serve
```

静的ページ・SPA（組込 QuickJS-NG）・PDF・Office 文書（`docx`/`xlsx`/`pptx`）を Redis や Node.js なしで処理でき、フルブラウザが必要な場合のみ Chrome CDP へ昇格します。`rustcrawl serve` は既定で `http://127.0.0.1:8080` にバインドします。

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/bench-dark.png">
    <img src="assets/bench-light.png" alt="64 KiB HTML → Markdown スループット比較: RustCrawl 4,391 pages/sec vs Firecrawl 公式イメージ 27〜103 pages/sec" width="740">
  </picture>
</p>

## 使用例

### 適応型 CLI（`auto`, `map`, `daemon`）

```bash
# 5 層適応抽出: サイトリーダー -> HTTP/埋込/PDF/Office -> QuickJS-NG -> Chrome CDP -> アーカイブ
rustcrawl auto https://tokio.rs/tokio/tutorial
rustcrawl auto https://tokio.rs/tokio/tutorial --outline
rustcrawl auto https://tokio.rs/tokio/tutorial --section "Spawning" --wrap-untrusted
rustcrawl auto https://tokio.rs/tokio/tutorial --query "spawn join handle" --token-budget 1000
rustcrawl auto ./report.pdf --tables --json
rustcrawl auto ./spec.docx --md

# チェックポイント再開対応の並列 NDJSON バッチ取得
cat urls.txt | rustcrawl auto --stdin --concurrency 8 --checkpoint done.jsonl

# サイト URL 列挙と Linux 共有 Chrome デーモン管理
rustcrawl map https://tokio.rs --limit 100 --json
rustcrawl daemon status
```

### 単一ページ取得（HTTP API）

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
<summary><b>クロール</b>（<code>POST /crawl</code>、NDJSON）</summary>

```bash
curl -sN http://127.0.0.1:8080/crawl \
  -H 'content-type: application/json' \
  -d '{"url":"https://example.com","pages":20,"depth":2,"stream":true}'
```

`"stream": true` を省くと非同期実行になり、`GET /runs/{id}/stream`（SSE）で購読できます。

</details>

<details>
<summary><b>サイト探索</b>（<code>GET /discover</code>）</summary>

```bash
curl -sG 'http://127.0.0.1:8080/discover' \
  --data-urlencode 'url=https://example.com' -d filter=docs -d limit=100
```

</details>

<details>
<summary><b>変更監視</b>（<code>POST /watch</code>、LCS 差分）</summary>

```bash
curl -s http://127.0.0.1:8080/watch \
  -H 'content-type: application/json' \
  -d '{"url":"https://example.com","only_main":true}'
```

`--watch-file watches.json` でスナップショットを原子的に保存します（`0600`）。

</details>

<details>
<summary><b>検索 + 読取</b>（<code>POST /search</code>、RustXNG 連携）</summary>

```bash
RUSTXNG_URL=http://127.0.0.1:29483 ./target/release/rustcrawl serve
```

```bash
curl -sN http://127.0.0.1:8080/search \
  -H 'content-type: application/json' \
  -d '{"query":"tokio runtime","limit":5,"search_mode":"hybrid","explain":true,"fetch_content":true,"stream":true}'
```

</details>

## Firecrawl 移行

既存クライアントの接続先を `http://127.0.0.1:8080` に変更するだけで動作します。全 `/v1/*` ルートで同じエンジン・認証・SSRF 防御を共有します。

| Firecrawl エンドポイント | RustCrawl バックエンド | 備考 |
| --- | --- | --- |
| `POST /v1/scrape` | `/fetch` | `markdown` / `html` / `rawHtml` / `links` / `includeTags` / `excludeTags` / `changeTracking`（LCS 差分）対応 |
| `POST /v1/batch/scrape`, `GET`/`DELETE /{id}` | `/batch`, `/runs/{id}` | ページング・キャンセル対応の非同期実行 |
| `POST /v1/crawl`, `GET`/`DELETE /{id}` | `/crawl`, `/runs/{id}` | 優先度付き探索・`Crawl-delay`・SimHash64 重複除去 |
| `POST /v1/map` | `/discover` | `robots.txt`・gzip XML サイトマップ・シードリンク |
| `POST /v1/search` | `/search` | RustXNG（`RUSTXNG_URL`）連携、`tbs` / `scrapeOptions` 対応 |
| `POST /v1/extract` | `/fetch` | 既定は JSON-LD / メタデータ抽出、`RUSTCRAWL_LLM_URL` 設定時は OpenAI 互換 LLM 抽出（未設定 `prompt` は `501`） |

`actions`・`waitFor`・`screenshot` はヘッドレスブラウザ未内蔵のため `warning` を返します。SPA 判定時は `metadata.spaHint = true` を設定します（`RUSTCRAWL_RENDERER_CMD="node tools/renderer.mjs"` で再描画可）。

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

| ツール | 内容 |
| --- | --- |
| `fetch_page` | 適応抽出（`tier`・`outline`・`section`・`query`・`tables`・`select`・`max_chars`・`token_budget`・`wrap_untrusted`・`archive_fallback`）とメタデータ・リンク・JSON-LD 取得 |
| `discover_site` | サイトマップとシードリンクからの URL 列挙 |
| `crawl_site` | `robots.txt`・`Crawl-delay`・SimHash64 重複除去に従うクロール |
| `watch_page` | LCS 行差分と `ETag` / `Last-Modified` による 304 再検証 |
| `search_and_read` | RustXNG メタ検索（全検索オプション・拡張レスポンス対応）と並列 Markdown 抽出 |

## インストール

- **crates.io**（Rust 1.89+、Linux x86_64/aarch64 と Apple silicon は `clang` が必要。他環境や `--no-default-features` はバイト一致の純 Rust フォールバックを使用）:

  ```bash
  cargo install rustcrawl --locked
  ```

- **Docker (GHCR)**:

  ```bash
  docker run --rm -p 127.0.0.1:8080:8080 ghcr.io/rustxng/rustcrawl:latest
  ```

  *（最小構成イメージのため `pdftotext` および `tools/renderer.mjs` 用の Node/Playwright は同梱していません。）*

- **ソース**:

  ```bash
  git clone https://github.com/RustXNG/RustCrawl.git
  cd RustCrawl
  cargo build --release --locked
  ```

CLI サブコマンド: `auto`, `map`, `daemon`, `serve`, `mcp`, `fetch`, `crawl`, `discover`, `watch`, `update`, `bench`。

アップデートは `rustcrawl update`（GitHub Release + `SHA256SUMS` 検証必須）または `rustcrawl update --from <repo-dir>`。

## HTTP API

| エンドポイント | 説明 |
| --- | --- |
| `GET` / `POST /fetch` | 単一 URL（`mode`: `markdown` / `text` / `full`） |
| `POST /batch` | 最大 256 URL（NDJSON / 非同期実行） |
| `POST /crawl` | SimHash64 重複除去・正規表現フィルタ付きクロール |
| `GET` / `POST /discover` | サイトマップ・シードリンク探索 |
| `POST /watch`, `GET /watches` | LCS 差分による変更監視 |
| `POST /search` | RustXNG 連携（`full=1`・`relevance_score`・`search_mode`・`explain`・`include_evidence`） |
| `GET /runs`, `GET` / `DELETE /runs/{id}` | 一覧・ページング・キャンセル（同時 32 件・全体 128 MiB 上限） |
| `GET /runs/{id}/stream` | SSE 配信（完了時終了・遅延時 `lagged` 通知） |
| `POST /mcp` | Streamable HTTP MCP エンドポイント（`rustcrawl mcp` stdio と同一ツール） |
| `GET /health`, `GET /metrics` | 実行環境情報と Prometheus カウンター |

<details>
<summary>環境変数とセキュリティ制限</summary>

- `RUSTCRAWL_TOKEN` / `RUSTCRAWL_KEYS`: 任意 Bearer API キー（単一またはカンマ区切り、SHA-256 定数時間比較）。未設定時は DNS リバインディング対策としてループバック / バインド先の `Host` ヘッダーのみ許可します。
- `RUSTCRAWL_RATE_LIMIT`: 任意レート制限（キー / IP あたり req/分、超過時 `429` + `Retry-After`）。
- `RUSTCRAWL_TRUST_PROXY_HEADERS` / `--trust-proxy-headers`: `X-Forwarded-For` によるレート制限バケット分割を有効化（信頼できるリバースプロキシ背後でのみ使用）。
- `RUSTCRAWL_PROXY` / `--proxy`, `RUSTCRAWL_ALLOW_PRIVATE_PROXY` / `--allow-private-proxy`, `RUSTCRAWL_ALLOWED_CIDRS` / `--allow-cidr`: オプトインの送信プロキシおよび許可対象 CIDR 設定。
- `RUSTCRAWL_RUNS_FILE`: 完了済み非同期ジョブを原子保存する任意パス（`0600`）。`/crawl`・`/batch`・`/v1/crawl`・`/v1/batch/scrape` は `x-rustcrawl-sig: sha256=…` HMAC 署名付き `webhook` フィールドにも対応します。
- `RUSTCRAWL_LLM_URL` / `RUSTCRAWL_LLM_KEY` / `RUSTCRAWL_LLM_MODEL`: `/v1/extract` 用の任意 OpenAI 互換エンドポイント。
- `RUSTXNG_URL`: `/search`・`/v1/search`・MCP `search_and_read` 用の接続先（専用クライアントで内部ホスト名を解決し、各結果 URL の取得は SSRF 固定クライアント経由）。
- `RUSTXNG_TOKEN`: `RUSTXNG_URL` に送る任意 Bearer トークン。
- `RUSTCRAWL_RENDERER_CMD`: `spa_hint = true` のページを再描画する任意コマンド（シェル不使用、`argv[1]` に URL を渡し、`NO_PROXY` をクリアしたループバック DNS ピン留め送信プロキシ経由で実行。同梱スクリプト: `tools/renderer.mjs`）。
- ネイティブ純 Rust PDF（表再構成・CJK/ToUnicode・空パスワード RC4/AES-128 復号に対応、未対応エンコーディングのみ任意 `pdftotext` フォールバック）および Office（脚注/文末脚注付き `docx`、Markdown/TSV `xlsx`、発表者ノート付き `pptx`）抽出を外部ツールなしで実行します。
- 組込 QuickJS-NG C11 マイクロ DOM サンドボックスはメモリ・スタック・CSS セレクタ・DOM 深度・サブリクエスト（`GET`/`HEAD`）・実行時間を厳格に制限します。
- `--public-only` 時の Chrome CDP 取得は組込ループバック DNS ピン留め HTTP/`CONNECT` 送信プロキシを経由します（`--disable-quic`・非プロキシ WebRTC UDP 無効化・`0700` 専用プロファイル・同一オリジン `Fetch.requestPaused` ヘッダー制限）。
- SQLite WAL キャッシュ（`0700` ディレクトリ・`0600` ファイル・`O_NOFOLLOW`）は全 5 テーブルで `public_only` とプライベート領域を分離します。
- DNS ピン留め SSRF 防御により非 HTTP(S)・認証情報付き URL・`localhost`・ループバック・RFC 1918・CGNAT・リンクローカル・ULA・文書用・NAT64（`64:ff9b::/96`, `64:ff9b:1::/48`）・SIIT・6to4・ベンチマーク（`2001:2::/48`）・ORCHID（`2001:10::/28`, `2001:20::/28`）・`3fff::/20`・`5f00::/16`・IPv4 互換/射影を拒否します。
- リダイレクトは最大 5 回・各ホップ再検証。カスタムヘッダー・Cookie・`--token-file` 認証情報・`307`/`308` POST ボディは初期オリジンのみに限定します。
- `unsafe` FFI は `crates/rc-native` に隔離し、x86_64 では実行時 CPU 判定（`AVX2 + FMA + POPCNT + BMI1 + BMI2`）で保護しています。純 Rust フォールバック（`--no-default-features`）はバイト一致の DOM 蒸留出力を生成します。詳細は [SECURITY.md](SECURITY.md)。

</details>

## ベンチマーク

`cargo run --release -- bench` で同梱の 64 KiB 日英混在合成 HTML マイクロベンチマークを AB/BA 交互順で実行できます（`--trials N` で試行回数変更、`--json` で生サンプル・中央値・IQR・バックエンド・CPU 機能を出力）。

### 外部比較スナップショット（リポジトリ未同梱）

AMD Ryzen 7 5700X・シングルスレッド・同一 66,010 バイト日英混在 HTML で、外部イメージ `ghcr.io/firecrawl/firecrawl:latest`（`16d94e5b`）と比較した結果です。外部 Docker イメージと比較ハーネスは本リポジトリに含まれておらず、`rustcrawl bench` で直接再現できるのは RustCrawl のマイクロベンチマークのみです。

| エンジン / 指標 | レイテンシ | スループット | サイズ / RSS |
| --- | ---: | ---: | ---: |
| **RustCrawl** `HTML → MD + Meta + Links + JSON-LD` | **0.23 ms** | **4,391 /s** | **11.7 MiB** バイナリ / **16.8 MiB** アイドル RSS |
| **RustCrawl** `Full Doc + Chunks + Hashes` | **0.27 ms** | **3,727 /s** | — |
| **RustCrawl** `DOM Distillation (distill_html)` | **0.21 ms** | **4,703 /s** | — |
| **Firecrawl** Go（`libhtml-to-markdown.so` + `postProcess`） | 9.68 ms | 103 /s | 1.16 GB API イメージ |
| **Firecrawl** Turndown（`turndown@7.2.5` + `joplin-gfm`） | 22.87 ms | 44 /s | 300 MiB RSS |
| **Firecrawl** Full（`transformHtml` + meta + links + Go + post） | 36.45 ms | 27 /s | 78 MiB RSS（DB/キュー別） |

RustCrawl の `/health` 起動時間は **6.3 ms**（`p50 = 0.40 ms`, `p99 = 0.49 ms`）。`cargo run --release -- bench`（または `--json`）で再現できます。

<details>
<summary>低レイヤーカーネル計測（合成 64 KiB）</summary>

AMD Ryzen 7 5700X（v2026.12.29・9 試行・AB/BA 交互順）での計測例です。`cargo run --release -- bench --json` で実行環境ごとの値を取得できます。

| カーネル | Rust スカラー | C11 / AVX2+FMA ASM | 倍率 |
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

HTTP 経由の双方向連携:

- **RustCrawl → RustXNG**: `RUSTXNG_URL` 設定で `/search`・`/v1/search`・MCP `search_and_read` を有効化（`full=1`・`max_results`・`mode`・`strategy`・`explain`・`include_evidence` を送信し、`relevance_score`・`suggestions`・`corrections`・`answers`・`infoboxes`・`timings`・`query_understanding` を返却）。
- **RustXNG → RustCrawl**: `[fetch]` に `provider = "rustcrawl"` を設定（[RustXNG/RustXNG#222](https://github.com/RustXNG/RustXNG/pull/222) でマージ済み）。

## ライセンス

[AGPL-3.0-or-later](LICENSE) · [Security](SECURITY.md) · [Contributing](CONTRIBUTING.md) · [Issues](https://github.com/RustXNG/RustCrawl/issues)
