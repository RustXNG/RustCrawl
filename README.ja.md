<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/wordmark-dark.png">
    <img src="assets/wordmark-light.png" alt="RustCrawl" width="360">
  </picture>
</h1>

<p align="center">
  Rust・C11・x86_64 AVX2 アセンブリによるシングルパス Web クローラー / Markdown 抽出器。単一バイナリで HTTP API・NDJSON/SSE ストリーミング・MCP を提供します。
</p>

<p align="center">
  <a href="README.md">English</a> · <a href="README.ko.md">한국어</a> · <a href="#使用例">使用例</a> · <a href="#mcp">MCP</a> · <a href="#インストール">インストール</a> · <a href="#ベンチマーク">ベンチマーク</a> · <a href="https://github.com/RustXNG/RustXNG">RustXNG</a>
</p>

```bash
cargo build --release
./target/release/rustcrawl serve
```

静的ページなら Redis・Node.js・ヘッドレスブラウザは不要です。既定で `http://127.0.0.1:8080` にバインドします。Docker や CLI は [インストール](#インストール) を参照してください。

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/bench-dark.png">
    <img src="assets/bench-light.png" alt="64 KiB HTML における dot_f32・find_byte・text_break・xxh64 の C11/AVX2 ASM と Rust スカラーの比較チャート" width="740">
  </picture>
</p>

## 使用例

### 単一ページ取得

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
<summary><b>クロールの例</b>（<code>POST /crawl</code>、NDJSON ストリーミング）</summary>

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

`"stream": true` を省くと非同期実行になり、`GET /runs/{id}/stream`（SSE）で購読できます。

</details>

<details>
<summary><b>サイト探索の例</b>（<code>GET /discover</code>）</summary>

```bash
curl -sG 'http://127.0.0.1:8080/discover' \
  --data-urlencode 'url=https://example.com' -d filter=docs -d limit=100
```

`robots.txt` のサイトマップ、XML/gzip サイトマップインデックス（展開上限 16 MiB）、フォールバックとしてシードページのリンクを読み込みます。

</details>

<details>
<summary><b>変更監視の例</b>（<code>POST /watch</code>、LCS 行差分）</summary>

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

`--watch-file watches.json` を指定すると、再起動をまたいでスナップショットを原子的に永続化します。

</details>

<details>
<summary><b>検索 + 読取の例</b>（<code>POST /search</code>、RustXNG 連携）</summary>

```bash
RUSTXNG_URL=http://127.0.0.1:29483 ./target/release/rustcrawl serve
```

```bash
curl -sN http://127.0.0.1:8080/search \
  -H 'content-type: application/json' \
  -d '{"query":"tokio runtime","limit":5,"fetch_content":true,"stream":true}'
```

起動中の [RustXNG](https://github.com/RustXNG/RustXNG) に問い合わせ、上位ヒットから並列で Markdown を抽出します。

</details>

上記の JSON 出力は説明用に抜粋・短縮した例です。

## MCP

stdio 設定:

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

公開される 5 つのツール:

| ツール | 内容 |
| --- | --- |
| `fetch_page` | メタデータ・リンク・JSON-LD を含むシングルパス抽出（Markdown / テキスト / HTML） |
| `discover_site` | `robots.txt`・XML/gzip サイトマップ・シードリンクからの URL 列挙 |
| `crawl_site` | `robots.txt`・`Crawl-delay`・SimHash64 重複除去に従う優先度付きクロール |
| `watch_page` | `(url, only_main)` 単位のスナップショット比較と LCS 行差分 |
| `search_and_read` | RustXNG メタ検索と並列 Markdown 抽出（`RUSTXNG_URL` 設定時） |

## インストール

- **ソースからビルド**（Rust 1.89+、Linux x86_64 では `clang`。それ以外の環境では安全な Rust 実装へ自動フォールバック）:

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

動作確認:

```bash
curl --fail http://127.0.0.1:8080/health
```

CLI サブコマンド: `serve`, `mcp`, `fetch`, `crawl`, `discover`, `watch`, `bench`。

## HTTP API

| エンドポイント | 説明 |
| --- | --- |
| `GET` / `POST /fetch` | 単一 URL 抽出（`mode`: `markdown` / `text` / `full`） |
| `POST /batch` | 最大 256 URL の並列取得（NDJSON ストリーム / 非同期実行） |
| `POST /crawl` | 優先度付きクロール（SimHash64 重複除去・パス正規表現フィルタ） |
| `GET` / `POST /discover` | サイトマップとシードリンクによる URL 列挙 |
| `POST /watch`, `GET /watches` | LCS 行差分による変更監視 |
| `POST /search` | RustXNG メタ検索と任意の並列抽出 |
| `GET /runs`, `GET` / `DELETE /runs/{id}` | 非同期実行の一覧・参照・キャンセル |
| `GET /runs/{id}/stream` | SSE による実行イベント配信 |
| `GET /health`, `GET /metrics` | 実行環境情報と Prometheus カウンター |

<details>
<summary>環境変数と安全制限</summary>

### 環境変数

- `RUSTCRAWL_TOKEN`: API エンドポイント用の任意 Bearer トークン（定数時間比較）
- `RUSTXNG_URL`: `/search` および MCP `search_and_read` 用の RustXNG ベース URL
- `RUSTXNG_TOKEN`: `RUSTXNG_URL` に転送する任意 Bearer トークン

### 取得とパーサーの制限

- URL 解析時と DNS 解決時の二段階で公開アドレスを検証（DNS ピン留め）し、HTTP(S) 以外・認証情報付き URL・`localhost`・ループバック・RFC 1918・CGNAT・リンクローカル・ULA・文書用・NAT64・6to4・IPv4 互換（`::a.b.c.d`）・IPv4 射影の予約範囲を拒否します。公開クライアントではプロキシを無効化しています。
- リダイレクトはホップごとに再検証します（最大 5 回）。呼び出し元のヘッダーと条件付きヘッダーはホップ 0 のみに送信します。
- Webhook 送信時も宛先アドレスを検証し、`Host`・`Connection`・`Content-Length`・`Transfer-Encoding`・署名ヘッダーを除去します。
- 応答ボディ、gzip サイトマップ（16 MiB）、非同期ジョブ保持量（64 MiB）、タグ属性数（256）、パーサースタック深さ（512）に上限があります。`unsafe` な FFI は `crates/rc-native` に隔離し、実行時の CPU 機能判定（`AVX2 + FMA + POPCNT + BMI1 + BMI2`）で保護しています。

</details>

## ベンチマーク

AMD Ryzen 7 5700X 上で計測（`--release`、見出し・ネストしたリスト・コードブロック・表・リンク・JSON-LD を含む 64 KiB の日英混在 HTML）。再現コマンド:

```bash
cargo run --release -- bench
```

| カーネル / パイプライン | Rust スカラー | C11 / AVX2+FMA ASM | 倍率 |
| --- | ---: | ---: | --- |
| `find_byte` | 2.62 GB/s (24.99 µs) | 60.28 GB/s (1.09 µs) | ~23x |
| `text_break` (`<`, `&`, `\0`) | 1.18 GB/s (55.61 µs) | 35.45 GB/s (1.85 µs) | ~30x |
| `ascii_lower` | 17.47 GB/s | 20.92 GB/s | ~1.2x |
| `xxh64` | 9.26 GB/s | 12.36 GB/s | ~1.3x |
| `strip_html` | 8,056 pages/s (124 µs) | 10,113 pages/s (99 µs) | ~1.3x |
| `HTML -> MD + Meta + Links + JSON-LD` | — | 3,395 pages/s (295 µs) | シングルパス / DOM なし |
| `Full Doc + Chunks + Hashes` | — | 1,270 pages/s (787 µs) | E2E |
| `dot_f32` (768-dim) | 11.59 GB/s (0.530 µs) | 132.02 GB/s (0.047 µs) | ~11x |

数値は CPU ブーストやバックグラウンド負荷で変動します。C11 / AVX2 アセンブリは CI 上で AddressSanitizer と UndefinedBehaviorSanitizer で検証しています。

## RustCrawl と Firecrawl の比較

セルフホスト版 [Firecrawl](https://github.com/firecrawl/firecrawl) との構造比較です（公開の Docker Compose 構成とドキュメントに基づく比較で、未計測の速度比較は含めていません）。

| | Firecrawl (セルフホスト) | RustCrawl |
| --- | --- | --- |
| **構成** | `api` (Node.js) + `playwright-service` + `redis` + `rabbitmq` + `nuq-postgres` | 単一 `10.1 MiB` バイナリ（Rust + C11 + AVX2 ASM） |
| **HTML → Markdown** | Node.js パイプライン + 任意ネイティブ補助 | DOM なしシングルパス C11 + AVX2 ASM（`O(N)`・固定スタック） |
| **クロール配信** | 非同期ジョブ + ポーリング / Webhook | NDJSON / SSE ライブ配信 + 非同期ジョブ + Webhook |
| **近重複の抑制** | 既定クロールに非内蔵 | SimHash64 内蔵（英語 + CJK UTF-8 シングル） |
| **変更監視** | フォーマット / モニター機能 | `(url, only_main)` 単位の LCS 行差分を内蔵 |
| **検索連携** | 内蔵検索 / 外部プロバイダー | [RustXNG](https://github.com/RustXNG/RustXNG) メタ検索直結（`/search`） |
| **MCP サーバー** | 別体の HTTP / OAuth MCP サーバー | 依存なしの `rustcrawl mcp`（stdio）を内蔵 |
| **JS レンダリング / LLM 抽出** | 内蔵（Playwright + LLM JSON） | 計画中・未内蔵（`spa_hint` 検知のみ） |

ヘッドレスブラウザ描画・アンチボット用プロキシ・LLM スキーマ抽出がすぐ必要な場合は Firecrawl が向いています。静的ドキュメントやサイト取得・ライブ配信・RustXNG 連携を最小構成で安定運用したい場合は RustCrawl が適しています。

## RustXNG

RustCrawl と [RustXNG](https://github.com/RustXNG/RustXNG) は HTTP 経由で双方向に連携できます。

- **RustCrawl → RustXNG**: `RUSTXNG_URL` を設定すると `/search` と MCP `search_and_read` が有効になります。
- **RustXNG → RustCrawl**: `[fetch]` に `provider = "rustcrawl"` を設定します（[RustXNG/RustXNG#222](https://github.com/RustXNG/RustXNG/pull/222)）。

## ライセンス

[AGPL-3.0-or-later](LICENSE)

[Issues](https://github.com/RustXNG/RustCrawl/issues) · [RustXNG](https://github.com/RustXNG/RustXNG)
