use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use axum::Router;
use axum::response::Html;
use axum::routing::get;
use rc_engine::crawl::{CrawlOpts, PageResult, run_crawl};
use rc_engine::sitemap::{DiscoverOpts, discover_site};
use rc_engine::{FetchClient, FetchConfig};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

async fn spawn_site() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let b1 = base.clone();
    let b2 = base.clone();

    let app = Router::new()
        .route(
            "/robots.txt",
            get(move || {
                let b = b1.clone();
                async move { format!("User-agent: *\nDisallow: /secret/\nSitemap: {b}/sitemap.xml\n") }
            }),
        )
        .route(
            "/sitemap.xml",
            get(move || {
                let b = b2.clone();
                async move {
                    format!(
                        r#"<urlset><url><loc>{b}/</loc></url><url><loc>{b}/guide</loc></url><url><loc>{b}/secret/x</loc></url></urlset>"#
                    )
                }
            }),
        )
        .route(
            "/",
            get(|| async {
                Html(
                    r#"<!DOCTYPE html><html lang="ja"><head>
<title>Home</title>
<script type="application/ld+json">{"@type":"WebSite","name":"Fixture"}</script>
</head><body>
<nav><a href="/nav">Nav</a></nav>
<main>
<h1>Zero-DOM Crawl</h1>
<p>This article describes our ultra-fast streaming web crawler implemented directly in Rust, C11, and x86_64 AVX2 assembly without any DOM tree allocation.</p>
<p>Check the <a href="/guide?utm_source=x">guide</a> and <a href="/dup">dup</a>.</p>
<pre><code class="language-python">def f():
    return 42</code></pre>
</main>
<footer>Foot</footer>
</body></html>"#,
                )
            }),
        )
        .route(
            "/guide",
            get(|| async {
                Html("<html><body><main><h1>Guide Page</h1><p>Unique tutorial content about streaming crawlers.</p></main></body></html>")
            }),
        )
        .route(
            "/dup",
            get(|| async {
                Html(
                    r#"<html><body><main>
<h1>Zero-DOM Crawl</h1>
<p>This article describes our ultra-fast streaming web crawler implemented directly in Rust, C11, and x86_64 AVX2 assembly without any DOM tree allocation.</p>
<p>Check the <a href="/guide">guide</a> and <a href="/dup">dup</a>.</p>
<pre><code class="language-python">def f():
    return 42</code></pre>
</main></body></html>"#,
                )
            }),
        )
        .route("/secret/x", get(|| async { Html("<p>Hidden</p>") }));

    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    base
}

#[tokio::test]
async fn streaming_crawl_and_discover_work_end_to_end() {
    let base = spawn_site().await;
    let client = FetchClient::new(FetchConfig {
        allow_private_for_tests: true,
        respect_robots: true,
        ..Default::default()
    })
    .unwrap();

    let disc = discover_site(
        &client,
        &base,
        &DiscoverOpts {
            limit: 50,
            filter: Some("guide".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(disc.used_sitemap);
    assert_eq!(disc.urls.len(), 1);
    assert!(disc.urls[0].url.ends_with("/guide"));

    let (tx, mut rx) = mpsc::channel(32);
    let summary = run_crawl(
        &client,
        &base,
        &CrawlOpts {
            pages: 10,
            depth: 2,
            use_sitemaps: true,
            dedupe_simhash: true,
            simhash_threshold: 4,
            ..Default::default()
        },
        Arc::new(AtomicBool::new(false)),
        tx,
    )
    .await
    .unwrap();

    let mut ok = Vec::new();
    while let Some(ev) = rx.recv().await {
        if let PageResult::Ok { doc, .. } = ev {
            ok.push(doc);
        }
    }
    assert!(ok.iter().any(|d| d.url.ends_with('/')));
    assert!(ok.iter().any(|d| d.url.ends_with("/guide")));
    assert!(!ok.iter().any(|d| d.url.contains("/secret/")));
    assert!(summary.duplicates >= 1, "expected /dup to be skipped");

    let home = ok.iter().find(|d| d.url.ends_with('/')).unwrap();
    assert!(home.content.contains("    return 42"));
    assert!(!home.content.contains("Foot"));
    assert!(!home.links.iter().any(|u| u.contains("utm_source")));
    assert_eq!(home.json_ld.len(), 1);
}
