//! Core engine for RustCrawl: original zero-DOM streaming web crawler and extractor.

pub mod crawl;
pub mod doc;
pub mod error;
pub mod filter;
pub mod llm;
pub mod net;
pub mod pdf;
mod persist;
pub mod render;
pub mod robots;
pub mod runs;
pub mod search;
pub mod sitemap;
pub mod url_norm;
pub mod watch;

pub use crawl::{CrawlOpts, CrawlSummary, PageResult, run_crawl, validate_crawl_opts};
pub use doc::{
    Chunk, ChunkKind, Document, ExtractMode, Meta, ParseOpts, chunk_markdown, parse_html_document,
    render_text_document, render_text_document_with_chunks,
};
pub use error::{Error, ErrorCode, Result};
pub use filter::filter_html_tags;
pub use llm::{LlmConfig, extract_with_llm};
pub use net::{
    FetchClient, FetchConfig, FetchHeaders, IpNet, Payload, Response, validate_public_url,
    validate_public_url_with_cidrs,
};
pub use pdf::{extract_pdf_document, is_pdf};
pub use render::{render_spa_html, render_spa_html_with_config};
pub use robots::Robots;
pub use runs::{RunEvent, RunKind, RunSnapshot, RunState, RunStore, WebhookTarget};
pub use search::{SearchHit, SearchQuery, query_rustxng};
pub use sitemap::{DiscoverOpts, DiscoverReport, DiscoveredUrl, discover_site};
pub use watch::{DiffEntry, DiffStatus, WatchStore, watch_scope};
