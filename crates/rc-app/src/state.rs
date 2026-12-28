use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rc_engine::FetchConfig;
use rc_engine::llm::LlmConfig;
use rc_engine::pipeline::{AutoContext, AutoOpts};
use rc_engine::search::{SearchClient, rustxng_client};
use rc_engine::{FetchClient, RunStore, WatchStore};
use tokio::sync::{OnceCell, Semaphore};

use crate::ratelimit::{ApiAuth, RateLimiter};

pub(crate) const GLOBAL_FETCH_LIMIT: usize = 64;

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
    pub search_client: SearchClient,
    pub fetch_sem: Arc<Semaphore>,
    pub runs: RunStore,
    pub watches: WatchStore,
    pub counters: Arc<Counters>,
    pub auth: Arc<ApiAuth>,
    pub limiter: Arc<RateLimiter>,
    pub rustxng_url: Option<Arc<str>>,
    pub renderer_cmd: Option<Arc<str>>,
    pub llm: Option<Arc<LlmConfig>>,
    pub bind_host: Option<Arc<str>>,
    pub trust_proxy_headers: bool,
    pub auto_ctx: Arc<OnceCell<AutoContext>>,
}

impl AppState {
    pub fn new(
        client: FetchClient,
        watches: WatchStore,
        token: Option<String>,
        rustxng_url: Option<String>,
    ) -> Self {
        let auth = match token {
            Some(t) if !t.is_empty() => ApiAuth::from_keys([t]),
            _ => ApiAuth::default(),
        };
        Self {
            client,
            search_client: rustxng_client().expect("search HTTP client init failed"),
            fetch_sem: Arc::new(Semaphore::new(GLOBAL_FETCH_LIMIT)),
            runs: RunStore::new(),
            watches,
            counters: Arc::new(Counters::default()),
            auth: Arc::new(auth),
            limiter: Arc::new(RateLimiter::new(None)),
            rustxng_url: rustxng_url.map(Arc::from),
            renderer_cmd: None,
            llm: None,
            bind_host: None,
            trust_proxy_headers: false,
            auto_ctx: Arc::new(OnceCell::new()),
        }
    }

    /// Shared pipeline context built from the server's fetch config.
    pub async fn auto_ctx(&self) -> Result<&AutoContext, String> {
        self.auto_ctx
            .get_or_try_init(|| async { AutoContext::new(&server_auto_opts(self.client.config())) })
            .await
    }

    pub fn with_auth(mut self, auth: ApiAuth) -> Self {
        self.auth = Arc::new(auth);
        self
    }

    pub fn with_limiter(mut self, limiter: RateLimiter) -> Self {
        self.limiter = Arc::new(limiter);
        self
    }

    pub fn with_runs_file(mut self, path: Option<PathBuf>) -> Self {
        self.runs = RunStore::with_persist(path);
        self
    }

    pub fn with_llm(mut self, llm: Option<LlmConfig>) -> Self {
        self.llm = llm.map(Arc::new);
        self
    }

    pub fn with_bind_host(mut self, host: String) -> Self {
        self.bind_host = Some(Arc::from(host));
        self
    }

    pub fn with_renderer_cmd(mut self, cmd: Option<String>) -> Self {
        self.renderer_cmd = cmd.filter(|s| !s.trim().is_empty()).map(Arc::from);
        self
    }

    pub fn with_trust_proxy_headers(mut self, trust: bool) -> Self {
        self.trust_proxy_headers = trust;
        self
    }
}

/// Context-level opts: no disk cache, no daemon, and the server's egress policy.
pub(crate) fn server_auto_opts(config: &FetchConfig) -> AutoOpts {
    AutoOpts {
        cache_policy: rc_engine::cache::CachePolicy::Disabled,
        no_daemon: true,
        timeout_ms: config.timeout.as_millis() as u64,
        allow_private: config.allow_private_proxy || config.allow_private_for_tests,
        proxies: config.proxy.clone().into_iter().collect(),
        ..AutoOpts::default()
    }
}
