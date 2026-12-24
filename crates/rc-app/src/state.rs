use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rc_engine::{FetchClient, RunStore, WatchStore};

#[derive(Default)]
pub struct Counters {
    pub fetch_total: AtomicU64,
    pub fetch_errors: AtomicU64,
    pub batch_total: AtomicU64,
    pub crawl_total: AtomicU64,
    pub discover_total: AtomicU64,
    pub watch_total: AtomicU64,
    pub search_total: AtomicU64,
    pub bytes_in: AtomicU64,
}

impl Counters {
    pub fn prometheus(&self, active_runs: usize, watches: usize) -> String {
        let c = rc_native::caps();
        format!(
            "# TYPE rustcrawl_fetch_total counter\n\
rustcrawl_fetch_total {}\n\
# TYPE rustcrawl_fetch_errors_total counter\n\
rustcrawl_fetch_errors_total {}\n\
# TYPE rustcrawl_batch_total counter\n\
rustcrawl_batch_total {}\n\
# TYPE rustcrawl_crawl_total counter\n\
rustcrawl_crawl_total {}\n\
# TYPE rustcrawl_discover_total counter\n\
rustcrawl_discover_total {}\n\
# TYPE rustcrawl_watch_total counter\n\
rustcrawl_watch_total {}\n\
# TYPE rustcrawl_search_total counter\n\
rustcrawl_search_total {}\n\
# TYPE rustcrawl_bytes_in_total counter\n\
rustcrawl_bytes_in_total {}\n\
# TYPE rustcrawl_active_runs gauge\n\
rustcrawl_active_runs {}\n\
# TYPE rustcrawl_watches gauge\n\
rustcrawl_watches {}\n\
# TYPE rustcrawl_native_active gauge\n\
rustcrawl_native_active {}\n\
# HELP rustcrawl_caps compiled={} avx2_fma={} popcnt={} bmi1={} bmi2={}\n",
            self.fetch_total.load(Ordering::Relaxed),
            self.fetch_errors.load(Ordering::Relaxed),
            self.batch_total.load(Ordering::Relaxed),
            self.crawl_total.load(Ordering::Relaxed),
            self.discover_total.load(Ordering::Relaxed),
            self.watch_total.load(Ordering::Relaxed),
            self.search_total.load(Ordering::Relaxed),
            self.bytes_in.load(Ordering::Relaxed),
            active_runs,
            watches,
            u8::from(rc_native::native_active()),
            c.compiled_native,
            c.avx2_fma,
            c.popcnt,
            c.bmi1,
            c.bmi2,
        )
    }
}

#[derive(Clone)]
pub struct AppState {
    pub client: FetchClient,
    pub runs: RunStore,
    pub watches: WatchStore,
    pub counters: Arc<Counters>,
    pub token: Option<Arc<str>>,
    pub rustxng_url: Option<Arc<str>>,
}

impl AppState {
    pub fn new(
        client: FetchClient,
        watches: WatchStore,
        token: Option<String>,
        rustxng_url: Option<String>,
    ) -> Self {
        Self {
            client,
            runs: RunStore::new(),
            watches,
            counters: Arc::new(Counters::default()),
            token: token.map(Arc::from),
            rustxng_url: rustxng_url.map(Arc::from),
        }
    }
}
