//! Pure-Rust Chrome DevTools Protocol client.
//!
//! Speaks RFC 6455 over loopback TCP to Chrome, so no Node.js or Playwright is
//! involved. Storage state is Playwright `storageState`-compatible and covers
//! `localStorage` as well as cookies.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rc_native::xxh64;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use url::Url;

use crate::egress_proxy::EgressProxy;

/// Largest accepted WebSocket message; keeps a runaway page from exhausting RAM.
const MAX_MESSAGE_BYTES: u64 = 64 * 1024 * 1024;
const DEVTOOLS_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_DEVTOOLS_RESPONSE: u64 = 4 * 1024 * 1024;
const MAX_HANDSHAKE_BYTES: usize = 16 * 1024;
const MAX_STATE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_OBSERVED_BODY_CHARS: usize = 256 * 1024;
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(20);
const SETUP_TIMEOUT: Duration = Duration::from_secs(8);
/// Longest a `by_hand` fetch waits for a human to clear a challenge.
const BY_HAND_TIMEOUT_MS: u64 = 180_000;
const DEFAULT_TIMEOUT_MS: u64 = 30_000;
/// Tokens per shingle window and sketch size for API fingerprints.
const SHINGLE_WINDOW: usize = 8;
const SHINGLE_SKETCH: usize = 64;
const SHINGLE_FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const SHINGLE_FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Cookie name prefixes that carry a bot-protection clearance.
const CLEARANCE_NAMES: [&str; 12] = [
    "cf_clearance",
    "__cf_bm",
    "_abck",
    "bm_sz",
    "ak_bmsc",
    "datadome",
    "__ddg1",
    "incap_ses_",
    "visid_incap_",
    "aws_waf_token",
    "awsalb",
    "awsalbcors",
];

/// How Chrome is displayed for a fetch.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserScreen {
    /// No window at all.
    #[default]
    Headless,
    /// A real window positioned far outside any display area.
    HeadedUnseen,
    /// A normal window the operator can see and interact with.
    InteractiveWindow,
}

/// One cookie in Playwright `storageState` form.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StorageCookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    /// Unix seconds; `-1` or `0` means a session cookie.
    #[serde(default)]
    pub expires: f64,
    #[serde(default, rename = "httpOnly")]
    pub http_only: bool,
    #[serde(default)]
    pub secure: bool,
    #[serde(default, rename = "sameSite", skip_serializing_if = "Option::is_none")]
    pub same_site: Option<String>,
}

/// Per-origin `localStorage` entries.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StorageOrigin {
    pub origin: String,
    #[serde(default, rename = "localStorage", with = "storage_entries")]
    pub local_storage: Vec<(String, String)>,
}

/// Reusable browser state, compatible with Playwright's `storageState` JSON.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StorageState {
    #[serde(default)]
    pub cookies: Vec<StorageCookie>,
    #[serde(default)]
    pub origins: Vec<StorageOrigin>,
}

impl StorageState {
    /// Returns the entries seeded for `origin`.
    pub fn local_storage_for(&self, origin: &str) -> &[(String, String)] {
        self.origins
            .iter()
            .find(|candidate| candidate.origin == origin)
            .map_or(&[], |candidate| candidate.local_storage.as_slice())
    }
}

/// One parameter set for a browser fetch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CdpFetchOpts {
    pub url: String,
    #[serde(default)]
    pub screen: BrowserScreen,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    /// CSS selector to await before capturing the DOM.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_for: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_headers: Vec<(String, String)>,
    /// Extra `Cookie` header pairs, e.g. `sid=abc; theme=dark`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_cookie: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_state: Option<StorageState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
    /// The URL was validated as public before reaching the browser.
    #[serde(default)]
    pub public_only: bool,
    /// Wait up to `BY_HAND_TIMEOUT_MS` for a human to clear a challenge.
    #[serde(default)]
    pub by_hand: bool,
    /// Capture JSON XHR and fetch responses, with shingle fingerprints.
    #[serde(default)]
    pub observe_apis: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chrome_path: Option<String>,
}

impl Default for CdpFetchOpts {
    fn default() -> Self {
        Self {
            url: String::new(),
            screen: BrowserScreen::Headless,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            wait_for: None,
            extra_headers: Vec::new(),
            extra_cookie: None,
            storage_state: None,
            proxy: None,
            public_only: true,
            by_hand: false,
            observe_apis: false,
            chrome_path: None,
        }
    }
}

impl CdpFetchOpts {
    /// Builds options for `url` with default timeouts.
    pub fn new(url: impl Into<String>, screen: BrowserScreen) -> Self {
        Self {
            url: url.into(),
            screen,
            ..Default::default()
        }
    }
}

/// A JSON response the page itself fetched.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ObservedApi {
    pub url: String,
    pub content_type: String,
    pub body: String,
    /// Bottom-k sketch of body shingles.
    pub shingles: Vec<u64>,
}

/// Everything a browser fetch produced.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CdpFetchResult {
    pub html: String,
    pub final_url: String,
    pub status: u16,
    pub content_type: String,
    pub elapsed_ms: u64,
    pub user_agent: String,
    /// `name=value` of the clearance cookie, when one was issued.
    pub clearance_cookie: Option<String>,
    pub clearance_ttl_secs: i64,
    pub exported_state: Option<StorageState>,
    pub observed_apis: Vec<ObservedApi>,
}

/// Opens `path` read-only, failing with `ELOOP` instead of following a symlink.
fn open_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path)
}

/// Loads a `storageState` JSON file, refusing symlinks.
pub fn load_storage_state(path: impl AsRef<Path>) -> Result<StorageState, String> {
    use std::io::Read;

    let path = path.as_ref();
    // O_NOFOLLOW plus fd metadata close the symlink TOCTOU window between check and read.
    let mut file =
        open_nofollow(path).map_err(|err| format!("storage state {}: {err}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|err| format!("storage state {}: {err}", path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "storage state {} is not a regular file",
            path.display()
        ));
    }
    if meta.len() > MAX_STATE_BYTES {
        return Err(format!("storage state {} is too large", path.display()));
    }
    let mut text = String::with_capacity(meta.len() as usize);
    file.read_to_string(&mut text)
        .map_err(|err| format!("storage state {}: {err}", path.display()))?;
    serde_json::from_str(&text).map_err(|err| format!("storage state {}: {err}", path.display()))
}

/// Writes a `storageState` JSON file atomically with mode `0600`.
pub fn save_storage_state(path: impl AsRef<Path>, state: &StorageState) -> Result<(), String> {
    let path = path.as_ref();
    if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(format!(
            "refusing to write through symlink {}",
            path.display()
        ));
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    std::fs::create_dir_all(&parent)
        .map_err(|err| format!("storage state dir {}: {err}", parent.display()))?;
    let body =
        serde_json::to_vec_pretty(state).map_err(|err| format!("encode storage state: {err}"))?;
    let temp = parent.join(format!(".{}.tmp", random_hex(8)));
    {
        use std::io::Write;
        // Owner-only from the first byte and symlink-refusing, so no shared temp window exists.
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = options
            .open(&temp)
            .map_err(|err| format!("storage state {}: {err}", temp.display()))?;
        file.write_all(&body)
            .map_err(|err| format!("storage state {}: {err}", temp.display()))?;
        file.sync_all()
            .map_err(|err| format!("storage state {}: {err}", temp.display()))?;
    }
    std::fs::rename(&temp, path).map_err(|err| {
        let _ = std::fs::remove_file(&temp);
        format!("storage state {}: {err}", path.display())
    })
}

/// Locates a Chrome-family binary.
///
/// A helium binary is only used when the caller names it explicitly, so an
/// unrelated default browser is never hijacked.
pub fn discover_chrome(explicit_path: Option<&str>) -> Option<PathBuf> {
    if let Some(path) = explicit_path.filter(|path| !path.trim().is_empty()) {
        let candidate = PathBuf::from(path);
        return is_executable_file(&candidate).then_some(candidate);
    }
    for variable in ["RUSTCRAWL_CHROME_PATH", "ZRAWL_CHROME_PATH"] {
        if let Some(value) = std::env::var_os(variable).filter(|value| !value.is_empty()) {
            let candidate = PathBuf::from(value);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    const NAMES: [&str; 7] = [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "brave-browser",
        "microsoft-edge",
        "microsoft-edge-stable",
    ];
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            for name in NAMES {
                let candidate = dir.join(name);
                if is_executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    playwright_chrome()
}

fn playwright_chrome() -> Option<PathBuf> {
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".cache"))
        })?
        .join("ms-playwright");
    let mut candidates: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(&cache).ok()?.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("chromium") {
            continue;
        }
        for (dir, binary) in [
            ("chrome-linux", "chrome"),
            ("chrome-linux64", "chrome"),
            ("chrome-headless-shell-linux64", "chrome-headless-shell"),
        ] {
            let candidate = entry.path().join(dir).join(binary);
            if is_executable_file(&candidate) {
                candidates.push(candidate);
            }
        }
    }
    candidates.sort();
    candidates.pop()
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Builds a bottom-k sketch of shingles over `text`.
///
/// Token windows survive markup noise, unlike a fixed byte window that one
/// attribute change can invalidate.
pub fn compute_shingles(text: &str) -> Vec<u64> {
    let tokens: Vec<u64> = text
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(|token| xxh64(token.to_ascii_lowercase().as_bytes(), 0))
        .collect();
    if tokens.is_empty() {
        return Vec::new();
    }
    let mut hashes: Vec<u64> = if tokens.len() < SHINGLE_WINDOW {
        vec![fold_window(&tokens)]
    } else {
        tokens.windows(SHINGLE_WINDOW).map(fold_window).collect()
    };
    hashes.sort_unstable();
    hashes.dedup();
    hashes.truncate(SHINGLE_SKETCH);
    hashes
}

fn fold_window(window: &[u64]) -> u64 {
    window.iter().fold(SHINGLE_FNV_OFFSET, |hash, token| {
        (hash ^ token).wrapping_mul(SHINGLE_FNV_PRIME)
    })
}

/// Returns the share of `query` shingles present in `target`.
pub fn shingle_containment(query: &[u64], target: &[u64]) -> f32 {
    if query.is_empty() || target.is_empty() {
        return 0.0;
    }
    let mut left: Vec<u64> = query.to_vec();
    let mut right: Vec<u64> = target.to_vec();
    left.sort_unstable();
    right.sort_unstable();
    let (mut i, mut j, mut shared) = (0usize, 0usize, 0usize);
    while i < left.len() && j < right.len() {
        match left[i].cmp(&right[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                shared += 1;
                i += 1;
                j += 1;
            }
        }
    }
    shared as f32 / left.len() as f32
}

/// A Chrome process with an isolated profile, reusable across fetches.
pub struct ChromeInstance {
    child: Child,
    profile: PathBuf,
    port: u16,
    ws_url: String,
    screen: BrowserScreen,
    client: tokio::sync::Mutex<Option<CdpClient>>,
    /// Pinned-egress proxy; dropped with the browser it belongs to.
    egress: tokio::sync::Mutex<Option<Arc<EgressProxy>>>,
}

impl ChromeInstance {
    /// Launches Chrome with a private `--user-data-dir`, without pinned egress.
    pub async fn launch(chrome_path: Option<&str>, screen: BrowserScreen) -> Result<Self, String> {
        Self::launch_with_egress(chrome_path, screen, false).await
    }

    /// Launches Chrome, forcing all browser traffic through a loopback proxy
    /// when `public_only`, so Chrome's own DNS resolution cannot be rebound.
    pub async fn launch_with_egress(
        chrome_path: Option<&str>,
        screen: BrowserScreen,
        public_only: bool,
    ) -> Result<Self, String> {
        let egress = if public_only {
            Some(Arc::new(
                EgressProxy::start_for_browser(true)
                    .await
                    .map_err(|err| format!("egress proxy: {err}"))?,
            ))
        } else {
            None
        };
        let binary = discover_chrome(chrome_path)
            .ok_or_else(|| "no Chrome binary found; set RUSTCRAWL_CHROME_PATH".to_string())?;
        #[cfg(unix)]
        let root = crate::daemon::private_runtime_dir().unwrap_or_else(std::env::temp_dir);
        #[cfg(not(unix))]
        let root = std::env::temp_dir();
        let profile = root.join(format!(
            "rustcrawl-chrome-{}-{}",
            std::process::id(),
            random_hex(6)
        ));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(&profile)
            .map_err(|err| format!("profile {}: {err}", profile.display()))?;

        let mut command = Command::new(&binary);
        command
            .arg("--remote-debugging-port=0")
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg("--disable-quic")
            .arg("--force-webrtc-ip-handling-policy=disable_non_proxied_udp")
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-blink-features=AutomationControlled")
            .arg("--disable-background-networking")
            .arg("--disable-component-update")
            .arg("--disable-client-side-phishing-detection")
            .arg("--disable-domain-reliability")
            .arg("--disable-sync")
            .arg("--disable-breakpad")
            .arg("--disable-hang-monitor")
            .arg("--disable-popup-blocking")
            .arg("--disable-prompt-on-repost")
            .arg("--disable-renderer-backgrounding")
            .arg("--disable-ipc-flooding-protection")
            .arg("--password-store=basic")
            .arg("--use-mock-keychain")
            .arg("--metrics-recording-only")
            .arg("--no-pings")
            .arg("--mute-audio")
            .arg("--hide-scrollbars")
            .arg("--lang=en-US")
            .arg("--accept-lang=en-US,en")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if let Some(proxy) = &egress {
            command.arg("--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1");
            command.arg(format!("--proxy-server={}", proxy.url()));
            // `<-loopback>` keeps even loopback destinations inside the proxy.
            command.arg("--proxy-bypass-list=<-loopback>");
        }
        match screen {
            BrowserScreen::Headless => {
                command.arg("--headless=new");
            }
            BrowserScreen::HeadedUnseen => {
                command
                    .arg("--window-position=-32000,-32000")
                    .arg("--window-size=1440,900");
            }
            BrowserScreen::InteractiveWindow => {
                command.arg("--window-size=1440,900");
            }
        }
        command.arg("about:blank");
        let child = command
            .spawn()
            .map_err(|err| format!("launch {}: {err}", binary.display()))?;

        let port = match wait_for_devtools_port(&profile).await {
            Ok(port) => port,
            Err(err) => {
                let mut instance = Self {
                    child,
                    profile,
                    port: 0,
                    ws_url: String::new(),
                    screen,
                    client: tokio::sync::Mutex::new(None),
                    egress: tokio::sync::Mutex::new(egress),
                };
                instance.kill();
                return Err(err);
            }
        };
        let ws_url = browser_ws_url(port).await?;
        Ok(Self {
            child,
            profile,
            port,
            ws_url,
            screen,
            client: tokio::sync::Mutex::new(None),
            egress: tokio::sync::Mutex::new(egress),
        })
    }

    /// Returns the browser-level WebSocket URL.
    pub fn ws_url(&self) -> &str {
        &self.ws_url
    }

    /// Returns the DevTools port.
    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn screen(&self) -> BrowserScreen {
        self.screen
    }

    /// Returns the Chrome process id, used for memory accounting.
    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    pub fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Replaces the browser after a memory-driven recycle.
    pub async fn shutdown(&mut self) {
        let client = self.client.get_mut().take();
        drop(client);
        self.kill();
    }

    fn kill(&mut self) {
        let _ = self.child.start_kill();
        let _ = std::fs::remove_dir_all(&self.profile);
    }

    /// Fetches `opts` through this browser.
    pub async fn fetch(&self, opts: &CdpFetchOpts) -> Result<CdpFetchResult, String> {
        let egress = self.egress_url(opts).await?;
        let mut guard = self.client.lock().await;
        if guard.is_none() {
            *guard = Some(CdpClient::connect(&self.ws_url).await?);
        }
        let client = guard.as_mut().expect("client initialised");
        match fetch_with_client(client, opts, egress.as_deref()).await {
            Ok(result) => Ok(result),
            Err(err) => {
                // A failed exchange can leave the socket out of step; reconnect next time.
                *guard = None;
                Err(err)
            }
        }
    }

    /// Returns the proxy URL that must carry this fetch, starting one on demand.
    ///
    /// A browser launched without `--proxy-server` (the shared daemon) still
    /// gets pinned egress, so a public fetch is never resolved twice.
    async fn egress_url(&self, opts: &CdpFetchOpts) -> Result<Option<String>, String> {
        // Explicit upstreams need a separate proxy for the lifetime of this context.
        if !opts.public_only || configured_proxy(opts)?.is_some() {
            return Ok(None);
        }
        let mut guard = self.egress.lock().await;
        if guard.is_none() {
            let proxy = EgressProxy::start_for_browser(true)
                .await
                .map_err(|err| format!("egress proxy: {err}"))?;
            *guard = Some(Arc::new(proxy));
        }
        Ok(guard.as_ref().map(|proxy| proxy.url()))
    }
}

impl Drop for ChromeInstance {
    fn drop(&mut self) {
        self.kill();
    }
}

async fn wait_for_devtools_port(profile: &Path) -> Result<u16, String> {
    let port_file = profile.join("DevToolsActivePort");
    let deadline = Instant::now() + LAUNCH_TIMEOUT;
    loop {
        if let Some(port) = std::fs::read_to_string(&port_file).ok().and_then(|text| {
            text.lines()
                .next()
                .and_then(|line| line.trim().parse::<u16>().ok())
        }) {
            return Ok(port);
        }
        if Instant::now() >= deadline {
            return Err("Chrome did not publish a DevTools port".to_string());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn browser_ws_url(port: u16) -> Result<String, String> {
    let version = http_get_json(port, "/json/version").await?;
    version
        .get("webSocketDebuggerUrl")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "DevTools did not expose a WebSocket URL".to_string())
}

async fn http_get_json(port: u16, path: &str) -> Result<Value, String> {
    tokio::time::timeout(DEVTOOLS_TIMEOUT, read_devtools_json(port, path))
        .await
        .map_err(|_| "devtools response timed out".to_string())?
}

async fn read_devtools_json(port: u16, path: &str) -> Result<Value, String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|err| format!("devtools connect: {err}"))?;
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(|err| format!("devtools request: {err}"))?;
    let mut body = Vec::new();
    stream
        .take(MAX_DEVTOOLS_RESPONSE + 1)
        .read_to_end(&mut body)
        .await
        .map_err(|err| format!("devtools response: {err}"))?;
    if body.len() as u64 > MAX_DEVTOOLS_RESPONSE {
        return Err("devtools response too large".into());
    }
    let split = body
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| "devtools response without headers".to_string())?;
    serde_json::from_slice(&body[split + 4..])
        .map_err(|err| format!("devtools response was not JSON: {err}"))
}

fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("OS RNG unavailable");
    buf.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0)
}

/// Serde adapter mapping `Vec<(String, String)>` to Playwright entry objects.
mod storage_entries {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize)]
    struct EntryRef<'a> {
        name: &'a str,
        value: &'a str,
    }

    #[derive(Deserialize)]
    struct EntryOwned {
        name: String,
        value: String,
    }

    pub fn serialize<S: Serializer>(
        entries: &[(String, String)],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let wire: Vec<EntryRef<'_>> = entries
            .iter()
            .map(|(name, value)| EntryRef { name, value })
            .collect();
        wire.serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<(String, String)>, D::Error> {
        let wire = Vec::<EntryOwned>::deserialize(deserializer)?;
        Ok(wire
            .into_iter()
            .map(|entry| (entry.name, entry.value))
            .collect())
    }
}

#[derive(Debug, Clone, Copy)]
struct Deadline(Instant);

impl Deadline {
    fn after(duration: Duration) -> Self {
        Self(Instant::now() + duration)
    }

    fn remaining(&self, label: &str) -> Result<Duration, String> {
        let now = Instant::now();
        if now >= self.0 {
            Err(format!("{label}: timed out"))
        } else {
            Ok(self.0 - now)
        }
    }

    fn expired(&self) -> bool {
        Instant::now() >= self.0
    }

    fn capped_by(self, other: Deadline) -> Deadline {
        Deadline(self.0.min(other.0))
    }
}

struct CdpClient {
    ws: WsClient,
    next_id: u64,
    /// Events seen while waiting, in arrival order.
    events: Vec<Value>,
    /// Policy applied to every `Fetch.requestPaused` event of the running fetch.
    policy: Option<RequestPolicy>,
}

/// Scheme, host, and port of an absolute URL; the unit of header scoping.
type OriginKey = (String, String, u16);

fn origin_key(raw: &str) -> Option<OriginKey> {
    let url = Url::parse(raw).ok()?;
    Some((
        url.scheme().to_string(),
        url.host_str()?.to_ascii_lowercase(),
        url.port_or_known_default()?,
    ))
}

/// Resource types never worth fetching for text extraction.
fn is_heavy_resource(kind: &str) -> bool {
    matches!(kind, "Image" | "Font" | "Media")
}

/// Vets requests the browser is about to make.
///
/// Chrome resolves and connects on its own, so a pause before the request leaves
/// the renderer is the only place where a private destination can be refused.
struct RequestPolicy {
    public_only: bool,
    origin: Option<OriginKey>,
    headers: Vec<(String, String)>,
}

impl RequestPolicy {
    fn new(opts: &CdpFetchOpts) -> Self {
        Self {
            public_only: opts.public_only,
            origin: origin_key(&opts.url),
            headers: opts.extra_headers.clone(),
        }
    }

    /// Whether the policy needs every request paused, not just heavy media.
    fn intercepts_all(&self) -> bool {
        self.public_only || !self.headers.is_empty()
    }

    /// Returns true when `url` is allowed to leave the browser.
    fn allows(&self, url: &str) -> bool {
        if !self.public_only {
            return true;
        }
        let Ok(parsed) = Url::parse(url) else {
            return false;
        };
        match parsed.scheme() {
            "http" | "https" => crate::net::validate_public_url(url).is_ok(),
            // Inline payloads never reach the network.
            "data" | "about" | "blob" => true,
            _ => false,
        }
    }

    /// Returns the headers to attach to `url`; none unless the origin matches exactly.
    fn headers_for(&self, url: &str) -> Option<&[(String, String)]> {
        if self.headers.is_empty() || self.origin.is_none() || origin_key(url) != self.origin {
            return None;
        }
        Some(self.headers.as_slice())
    }
}

/// Merges `extra` into the paused request's headers, replacing same-named ones.
///
/// `Fetch.continueRequest` replaces the whole header set, so the request's own
/// headers are forwarded and `None` means "do not override" instead of risking a
/// request stripped of its cookies and agent headers.
fn merge_headers(request: Option<&Value>, extra: &[(String, String)]) -> Option<Vec<Value>> {
    let headers = request
        .and_then(|request| request.get("headers"))
        .and_then(Value::as_object)
        .filter(|headers| !headers.is_empty())?;
    let mut merged: Vec<(String, String)> = headers
        .iter()
        .map(|(name, value)| (name.clone(), value.as_str().unwrap_or_default().into()))
        .collect();
    for (name, value) in extra {
        merged.retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
        merged.push((name.clone(), value.clone()));
    }
    Some(
        merged
            .into_iter()
            .map(|(name, value)| json!({ "name": name, "value": value }))
            .collect(),
    )
}

impl CdpClient {
    async fn connect(ws_url: &str) -> Result<Self, String> {
        Ok(Self {
            ws: WsClient::connect(ws_url).await?,
            next_id: 0,
            events: Vec::new(),
            policy: None,
        })
    }

    async fn send(
        &mut self,
        session: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<u64, String> {
        self.next_id += 1;
        let id = self.next_id;
        let mut message = json!({ "id": id, "method": method, "params": params });
        if let Some(session) = session {
            message["sessionId"] = Value::String(session.to_string());
        }
        self.ws.send_text(&message.to_string()).await?;
        Ok(id)
    }

    async fn call(
        &mut self,
        session: Option<&str>,
        method: &str,
        params: Value,
        deadline: Deadline,
    ) -> Result<Value, String> {
        let id = self.send(session, method, params).await?;
        loop {
            let remaining = deadline.remaining(method)?;
            let text = tokio::time::timeout(remaining, self.ws.recv())
                .await
                .map_err(|_| format!("{method}: timed out"))??;
            let value: Value = serde_json::from_str(&text)
                .map_err(|err| format!("{method}: invalid message: {err}"))?;
            if value.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(error) = value.get("error") {
                    return Err(format!("{method}: {error}"));
                }
                return Ok(value.get("result").cloned().unwrap_or(Value::Null));
            }
            self.dispatch(value).await?;
        }
    }

    /// Waits until `wanted` accepts an event already queued or newly arrived.
    async fn pump<F>(
        &mut self,
        deadline: Deadline,
        label: &str,
        mut wanted: F,
    ) -> Result<Value, String>
    where
        F: FnMut(&Value) -> bool + Send,
    {
        if let Some(position) = self.events.iter().position(&mut wanted) {
            return Ok(self.events[position].clone());
        }
        loop {
            let remaining = deadline.remaining(label)?;
            let text = tokio::time::timeout(remaining, self.ws.recv())
                .await
                .map_err(|_| format!("{label}: timed out"))??;
            let value: Value = serde_json::from_str(&text)
                .map_err(|err| format!("{label}: invalid message: {err}"))?;
            self.dispatch(value.clone()).await?;
            if wanted(&value) {
                return Ok(value);
            }
        }
    }

    async fn dispatch(&mut self, value: Value) -> Result<(), String> {
        if value.get("method").and_then(Value::as_str) == Some("Fetch.requestPaused") {
            self.handle_paused(&value).await?;
        }
        self.events.push(value);
        // Bound memory on long-lived browsers.
        if self.events.len() > 4096 {
            self.events.drain(..2048);
        }
        Ok(())
    }

    /// Fails or continues a paused request without waiting for the reply.
    async fn handle_paused(&mut self, event: &Value) -> Result<(), String> {
        let params = event.get("params").cloned().unwrap_or(Value::Null);
        let Some(request_id) = params.get("requestId").and_then(Value::as_str) else {
            return Ok(());
        };
        let session = event.get("sessionId").and_then(Value::as_str);
        let request = params.get("request");
        let kind = params
            .get("resourceType")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let url = request
            .and_then(|request| request.get("url"))
            .and_then(Value::as_str)
            .unwrap_or_default();

        let blocked = is_heavy_resource(kind)
            || self
                .policy
                .as_ref()
                .is_some_and(|policy| !policy.allows(url));
        if blocked {
            return self
                .send(
                    session,
                    "Fetch.failRequest",
                    json!({ "requestId": request_id, "errorReason": "BlockedByClient" }),
                )
                .await
                .map(|_| ());
        }

        let mut continue_params = json!({ "requestId": request_id });
        if let Some(headers) = self
            .policy
            .as_ref()
            .and_then(|policy| policy.headers_for(url))
            .and_then(|extra| merge_headers(request, extra))
        {
            continue_params["headers"] = Value::Array(headers);
        }
        self.send(session, "Fetch.continueRequest", continue_params)
            .await
            .map(|_| ())
    }
}

fn configured_proxy(opts: &CdpFetchOpts) -> Result<Option<&str>, String> {
    let proxy = opts
        .proxy
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty());
    if let Some(raw) = proxy
        && !Url::parse(raw).is_ok_and(|url| {
            matches!(url.scheme(), "http" | "socks5" | "socks5h") && url.host().is_some()
        })
    {
        return Err("invalid browser proxy: expected http, socks5, or socks5h".into());
    }
    Ok(proxy)
}

async fn fetch_with_client(
    client: &mut CdpClient,
    opts: &CdpFetchOpts,
    egress: Option<&str>,
) -> Result<CdpFetchResult, String> {
    if opts.url.trim().is_empty() {
        return Err("fetch: empty url".to_string());
    }
    let started = Instant::now();
    let wait_ms = if opts.by_hand {
        opts.timeout_ms.max(BY_HAND_TIMEOUT_MS)
    } else {
        opts.timeout_ms.max(1_000)
    };
    let deadline = Deadline::after(Duration::from_millis(wait_ms));
    let setup = Deadline::after(SETUP_TIMEOUT).capped_by(deadline);
    client.events.clear();

    let mut context_params = json!({ "disposeOnDetach": true });
    let upstream = configured_proxy(opts)?;
    let pinned = if opts.public_only && (upstream.is_some() || egress.is_none()) {
        Some(
            EgressProxy::start(true, upstream)
                .await
                .map_err(|err| format!("egress proxy: {err}"))?,
        )
    } else {
        None
    };
    let pinned_url = pinned.as_ref().map(|proxy| proxy.url());
    let proxy = if opts.public_only {
        pinned_url.as_deref().or(egress)
    } else {
        upstream
    };
    if let Some(proxy) = proxy {
        context_params["proxyServer"] = Value::String(proxy.to_string());
        context_params["proxyBypassList"] = Value::String("<-loopback>".to_string());
    }
    let context = client
        .call(None, "Target.createBrowserContext", context_params, setup)
        .await?;
    let context_id = context
        .get("browserContextId")
        .and_then(Value::as_str)
        .ok_or_else(|| "fetch: no browser context".to_string())?
        .to_string();

    let target = client
        .call(
            None,
            "Target.createTarget",
            json!({ "url": "about:blank", "browserContextId": context_id }),
            setup,
        )
        .await?;
    let target_id = target
        .get("targetId")
        .and_then(Value::as_str)
        .ok_or_else(|| "fetch: no target".to_string())?
        .to_string();
    let attached = client
        .call(
            None,
            "Target.attachToTarget",
            json!({ "targetId": target_id, "flatten": true }),
            setup,
        )
        .await?;
    let session = attached
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or_else(|| "fetch: no session".to_string())?
        .to_string();

    let outcome = {
        client.policy = Some(RequestPolicy::new(opts));
        let outcome = run_navigation(client, opts, &context_id, &session, deadline).await;
        client.policy = None;
        outcome
    };

    // Isolated contexts keep cookies and storage from leaking between fetches.
    let _ = client
        .call(
            None,
            "Target.disposeBrowserContext",
            json!({ "browserContextId": context_id }),
            Deadline::after(Duration::from_secs(3)),
        )
        .await;

    let mut result = outcome?;
    result.elapsed_ms = started.elapsed().as_millis() as u64;
    Ok(result)
}

async fn run_navigation(
    client: &mut CdpClient,
    opts: &CdpFetchOpts,
    context_id: &str,
    session: &str,
    deadline: Deadline,
) -> Result<CdpFetchResult, String> {
    let setup = Deadline::after(SETUP_TIMEOUT).capped_by(deadline);
    client
        .call(Some(session), "Page.enable", json!({}), setup)
        .await?;
    client
        .call(Some(session), "Network.enable", json!({}), setup)
        .await?;
    // Vetting needs every request to pause; otherwise only heavy media is worth stopping.
    let patterns = if client
        .policy
        .as_ref()
        .is_some_and(RequestPolicy::intercepts_all)
    {
        json!([{ "urlPattern": "*", "requestStage": "Request" }])
    } else {
        json!([
            { "urlPattern": "*", "resourceType": "Image", "requestStage": "Request" },
            { "urlPattern": "*", "resourceType": "Font", "requestStage": "Request" },
            { "urlPattern": "*", "resourceType": "Media", "requestStage": "Request" },
        ])
    };
    client
        .call(
            Some(session),
            "Fetch.enable",
            json!({ "patterns": patterns }),
            setup,
        )
        .await?;

    if let Some(state) = opts.storage_state.as_ref() {
        if !state.cookies.is_empty() {
            let cookies: Vec<Value> = state.cookies.iter().map(storage_cookie_param).collect();
            client
                .call(
                    None,
                    "Storage.setCookies",
                    json!({ "cookies": cookies, "browserContextId": context_id }),
                    setup,
                )
                .await?;
        }
        if !state.origins.is_empty() {
            client
                .call(
                    Some(session),
                    "Page.addScriptToEvaluateOnNewDocument",
                    json!({ "source": local_storage_seed(state, &opts.url), "runImmediately": true }),
                    setup,
                )
                .await?;
        }
    }

    if let Some(cookie) = opts.extra_cookie.as_deref() {
        for (name, value) in parse_cookie_header(cookie) {
            let _ = client
                .call(
                    Some(session),
                    "Network.setCookie",
                    json!({ "name": name, "value": value, "url": opts.url }),
                    setup,
                )
                .await;
        }
    }

    client
        .call(
            Some(session),
            "Page.navigate",
            json!({ "url": opts.url }),
            setup,
        )
        .await?;

    let mut loaded = false;
    let load_deadline = Deadline::after(Duration::from_millis(15_000)).capped_by(deadline);
    let _ = client
        .pump(load_deadline, "navigate", |event| {
            match event.get("method").and_then(Value::as_str) {
                Some("Page.loadEventFired") => loaded = true,
                Some("Network.loadingFailed") => {}
                _ => {}
            }
            loaded
        })
        .await;

    wait_for_dom(client, session, deadline).await;

    if let Some(selector) = opts
        .wait_for
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        wait_for_selector(client, session, selector, deadline).await?;
    }
    if opts.by_hand {
        wait_for_manual_clear(client, session, deadline).await?;
    }

    let html = eval_string(
        client,
        session,
        "document.documentElement ? document.documentElement.outerHTML : ''",
        deadline,
    )
    .await?;
    let final_url = eval_string(client, session, "location.href", deadline).await?;
    let user_agent = eval_string(client, session, "navigator.userAgent", deadline)
        .await
        .unwrap_or_default();

    let (status, content_type) = document_response(&client.events);
    let cookies = collect_cookies(client, context_id, deadline).await;
    let (clearance_cookie, clearance_ttl_secs) = clearance(&cookies);
    let exported_state = export_state(client, session, cookies, deadline).await;
    let observed_apis = if opts.observe_apis {
        observe_apis(client, session, deadline).await
    } else {
        Vec::new()
    };

    Ok(CdpFetchResult {
        html,
        final_url,
        status,
        content_type,
        elapsed_ms: 0,
        user_agent,
        clearance_cookie,
        clearance_ttl_secs,
        exported_state: Some(exported_state),
        observed_apis,
    })
}

async fn wait_for_dom(client: &mut CdpClient, session: &str, deadline: Deadline) {
    let mut previous = usize::MAX;
    let mut stable = 0u32;
    let mut rounds = 0u32;
    while !deadline.expired() && rounds < 60 {
        rounds += 1;
        let size = eval_u64(
            client,
            session,
            "document.documentElement ? document.documentElement.outerHTML.length : 0",
            deadline,
        )
        .await
        .unwrap_or(0) as usize;
        if size > 0 && size == previous {
            stable += 1;
            if stable >= 2 {
                return;
            }
        } else {
            stable = 0;
            previous = size;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

async fn wait_for_selector(
    client: &mut CdpClient,
    session: &str,
    selector: &str,
    deadline: Deadline,
) -> Result<(), String> {
    let expression = format!(
        "document.querySelector({}) !== null",
        serde_json::to_string(selector).map_err(|err| format!("selector: {err}"))?
    );
    while !deadline.expired() {
        if eval_bool(client, session, &expression, deadline)
            .await
            .unwrap_or(false)
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    Err(format!("wait_for: selector {selector} never appeared"))
}

async fn wait_for_manual_clear(
    client: &mut CdpClient,
    session: &str,
    deadline: Deadline,
) -> Result<(), String> {
    const CHALLENGE_MARKERS: [&str; 5] = [
        "Just a moment",
        "cf-challenge",
        "Verify you are human",
        "_Incapsula_Resource",
        "Attention Required",
    ];
    let expression = format!(
        "(() => {{ const text = document.body ? document.body.innerText : ''; \
         const markers = {}; \
         return text.length > 200 && !markers.some((marker) => text.includes(marker)); }})()",
        serde_json::to_string(&CHALLENGE_MARKERS).map_err(|err| format!("markers: {err}"))?
    );
    while !deadline.expired() {
        if eval_bool(client, session, &expression, deadline)
            .await
            .unwrap_or(false)
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    Err("by_hand: challenge was not cleared in time".to_string())
}

async fn collect_cookies(
    client: &mut CdpClient,
    context_id: &str,
    deadline: Deadline,
) -> Vec<StorageCookie> {
    let result = client
        .call(
            None,
            "Storage.getCookies",
            json!({ "browserContextId": context_id }),
            Deadline::after(SETUP_TIMEOUT).capped_by(deadline),
        )
        .await;
    let Ok(result) = result else {
        return Vec::new();
    };
    result
        .get("cookies")
        .and_then(Value::as_array)
        .map(|cookies| cookies.iter().filter_map(cookie_from_cdp).collect())
        .unwrap_or_default()
}

fn cookie_from_cdp(value: &Value) -> Option<StorageCookie> {
    Some(StorageCookie {
        name: value.get("name")?.as_str()?.to_string(),
        value: value.get("value")?.as_str()?.to_string(),
        domain: value.get("domain")?.as_str()?.to_string(),
        path: value.get("path")?.as_str().unwrap_or("/").to_string(),
        expires: value.get("expires").and_then(Value::as_f64).unwrap_or(-1.0),
        http_only: value
            .get("httpOnly")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        secure: value
            .get("secure")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        same_site: value
            .get("sameSite")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
    })
}

fn storage_cookie_param(cookie: &StorageCookie) -> Value {
    let mut params = json!({
        "name": cookie.name,
        "value": cookie.value,
        "domain": cookie.domain,
        "path": if cookie.path.is_empty() { "/" } else { cookie.path.as_str() },
        "httpOnly": cookie.http_only,
        "secure": cookie.secure,
    });
    // A missing expiry keeps the cookie a session cookie, matching Playwright's -1.
    if cookie.expires > 0.0 {
        params["expires"] = json!(cookie.expires);
    }
    if let Some(same_site) = cookie.same_site.as_deref()
        && matches!(same_site, "Strict" | "Lax" | "None")
    {
        params["sameSite"] = Value::String(same_site.to_string());
    }
    params
}

fn local_storage_seed(state: &StorageState, target_url: &str) -> String {
    let Ok(target) = Url::parse(target_url) else {
        return String::new();
    };
    let target_origin = target.origin().ascii_serialization();
    let items = state.local_storage_for(&target_origin);
    if items.is_empty() {
        return String::new();
    }
    let origin = json!(target_origin);
    let entries = json!(items);
    format!(
        "(() => {{ try {{ if (location.origin !== {origin}) return; \
         for (const [key, value] of {entries}) {{ localStorage.setItem(key, value); }} \
         }} catch (error) {{ console.debug('rustcrawl localStorage seed failed', error); }} }})();"
    )
}

fn parse_cookie_header(header: &str) -> Vec<(String, String)> {
    header
        .split(';')
        .filter_map(|pair| pair.trim().split_once('='))
        .map(|(name, value)| (name.trim().to_string(), value.trim().to_string()))
        .filter(|(name, _)| !name.is_empty())
        .collect()
}

fn document_response(events: &[Value]) -> (u16, String) {
    for event in events.iter().rev() {
        if event.get("method").and_then(Value::as_str) != Some("Network.responseReceived") {
            continue;
        }
        let params = event.get("params");
        let kind = params
            .and_then(|params| params.get("type"))
            .and_then(Value::as_str);
        if kind != Some("Document") {
            continue;
        }
        let Some(response) = params.and_then(|params| params.get("response")) else {
            continue;
        };
        let status = response.get("status").and_then(Value::as_u64).unwrap_or(0) as u16;
        let mime = response
            .get("mimeType")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        return (status, mime);
    }
    (0, String::new())
}

fn clearance(cookies: &[StorageCookie]) -> (Option<String>, i64) {
    let now = now_unix();
    let mut best: Option<(&StorageCookie, i64)> = None;
    for cookie in cookies {
        let name = cookie.name.to_ascii_lowercase();
        if !CLEARANCE_NAMES.iter().any(|known| name.starts_with(known)) {
            continue;
        }
        let expires = if cookie.expires > 0.0 {
            cookie.expires as i64
        } else {
            now + 3600
        };
        let ttl = (expires - now).max(0);
        if best.is_none_or(|(_, current)| ttl > current) {
            best = Some((cookie, ttl));
        }
    }
    match best {
        Some((cookie, ttl)) => (Some(format!("{}={}", cookie.name, cookie.value)), ttl),
        None => (None, 0),
    }
}

async fn export_state(
    client: &mut CdpClient,
    session: &str,
    cookies: Vec<StorageCookie>,
    deadline: Deadline,
) -> StorageState {
    let origin = eval_string(client, session, "location.origin", deadline)
        .await
        .unwrap_or_default();
    let entries = eval_string(
        client,
        session,
        "JSON.stringify(Object.fromEntries(Object.keys(localStorage).map((key) => [key, localStorage.getItem(key)])))",
        deadline,
    )
    .await
    .ok()
    .and_then(|text| serde_json::from_str::<Map<String, Value>>(&text).ok())
    .map(|items| {
        items
            .into_iter()
            .filter_map(|(name, value)| value.as_str().map(|value| (name, value.to_string())))
            .collect::<Vec<(String, String)>>()
    })
    .unwrap_or_default();

    let mut origins = Vec::new();
    if !entries.is_empty() && !origin.is_empty() {
        origins.push(StorageOrigin {
            origin,
            local_storage: entries,
        });
    }
    StorageState { cookies, origins }
}

async fn observe_apis(
    client: &mut CdpClient,
    session: &str,
    deadline: Deadline,
) -> Vec<ObservedApi> {
    let mut candidates: Vec<(String, String, String)> = Vec::new();
    for event in &client.events {
        if event.get("method").and_then(Value::as_str) != Some("Network.responseReceived") {
            continue;
        }
        let Some(params) = event.get("params") else {
            continue;
        };
        let kind = params
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !matches!(kind, "XHR" | "Fetch") {
            continue;
        }
        let Some(response) = params.get("response") else {
            continue;
        };
        let mime = response
            .get("mimeType")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !mime.contains("json") {
            continue;
        }
        let url = response
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if !is_public_api_url(&url) {
            continue;
        }
        let Some(request_id) = params.get("requestId").and_then(Value::as_str) else {
            continue;
        };
        if candidates.len() >= 16 {
            break;
        }
        candidates.push((request_id.to_string(), url, mime.to_string()));
    }

    let mut observed = Vec::new();
    for (request_id, url, content_type) in candidates {
        let body = client
            .call(
                Some(session),
                "Network.getResponseBody",
                json!({ "requestId": request_id }),
                Deadline::after(SETUP_TIMEOUT).capped_by(deadline),
            )
            .await;
        let Ok(body) = body else {
            continue;
        };
        if body
            .get("base64Encoded")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            // Binary payloads are not API bodies worth distilling.
            continue;
        }
        let Some(text) = body.get("body").and_then(Value::as_str) else {
            continue;
        };
        let text: String = text.chars().take(MAX_OBSERVED_BODY_CHARS).collect();
        observed.push(ObservedApi {
            shingles: compute_shingles(&text),
            url,
            content_type,
            body: text,
        });
    }
    observed
}

fn is_public_api_url(url: &str) -> bool {
    crate::net::validate_public_url(url).is_ok()
}

async fn eval_string(
    client: &mut CdpClient,
    session: &str,
    expression: &str,
    deadline: Deadline,
) -> Result<String, String> {
    let result = client
        .call(
            Some(session),
            "Runtime.evaluate",
            json!({ "expression": expression, "returnByValue": true, "awaitPromise": true }),
            deadline,
        )
        .await?;
    if let Some(exception) = result.get("exceptionDetails") {
        return Err(format!("evaluate: {exception}"));
    }
    Ok(result
        .get("result")
        .and_then(|value| value.get("value"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string())
}

async fn eval_u64(
    client: &mut CdpClient,
    session: &str,
    expression: &str,
    deadline: Deadline,
) -> Result<u64, String> {
    let result = client
        .call(
            Some(session),
            "Runtime.evaluate",
            json!({ "expression": expression, "returnByValue": true }),
            deadline,
        )
        .await?;
    Ok(result
        .get("result")
        .and_then(|value| value.get("value"))
        .and_then(|value| value.as_u64().or_else(|| value.as_f64().map(|n| n as u64)))
        .unwrap_or(0))
}

async fn eval_bool(
    client: &mut CdpClient,
    session: &str,
    expression: &str,
    deadline: Deadline,
) -> Result<bool, String> {
    let result = client
        .call(
            Some(session),
            "Runtime.evaluate",
            json!({ "expression": expression, "returnByValue": true }),
            deadline,
        )
        .await?;
    Ok(result
        .get("result")
        .and_then(|value| value.get("value"))
        .and_then(Value::as_bool)
        .unwrap_or(false))
}

/// Minimal RFC 6455 client: no extensions, no TLS, no server-side framing.
struct WsClient {
    stream: TcpStream,
    fragments: Option<Vec<u8>>,
}

impl WsClient {
    async fn connect(ws_url: &str) -> Result<Self, String> {
        tokio::time::timeout(DEVTOOLS_TIMEOUT, Self::handshake(ws_url))
            .await
            .map_err(|_| "websocket handshake timed out".to_string())?
    }

    async fn handshake(ws_url: &str) -> Result<Self, String> {
        let (host, port, path) = parse_ws_url(ws_url)?;
        let mut stream = TcpStream::connect((host.as_str(), port))
            .await
            .map_err(|err| format!("websocket connect {host}:{port}: {err}"))?;
        let key = base64_encode(&random_bytes::<16>());
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        stream
            .write_all(request.as_bytes())
            .await
            .map_err(|err| format!("websocket handshake: {err}"))?;

        let mut head = Vec::with_capacity(512);
        loop {
            let mut byte = [0u8; 1];
            stream
                .read_exact(&mut byte)
                .await
                .map_err(|err| format!("websocket handshake: {err}"))?;
            head.push(byte[0]);
            if head.len() >= MAX_HANDSHAKE_BYTES {
                return Err("websocket handshake: headers too large".to_string());
            }
            if head.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        let head = String::from_utf8_lossy(&head).to_string();
        if !head.starts_with("HTTP/1.1 101") {
            let status = head.lines().next().unwrap_or_default().to_string();
            return Err(format!("websocket upgrade refused: {status}"));
        }
        let accepted = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("sec-websocket-accept")
                    .then(|| value.trim().to_string())
            })
            .unwrap_or_default();
        if accepted != accept_key(&key) {
            return Err("websocket handshake: bad Sec-WebSocket-Accept".to_string());
        }
        Ok(Self {
            stream,
            fragments: None,
        })
    }

    async fn send_text(&mut self, text: &str) -> Result<(), String> {
        self.send_frame(0x1, text.as_bytes()).await
    }

    async fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        let frame = encode_frame(opcode, payload, &random_bytes::<4>())?;
        self.stream
            .write_all(&frame)
            .await
            .map_err(|err| format!("websocket write: {err}"))
    }

    /// Reads one full text message, answering pings and close frames.
    async fn recv(&mut self) -> Result<String, String> {
        loop {
            let frame = read_frame(&mut self.stream, self.fragments.as_ref().map(Vec::len)).await?;
            match frame.opcode {
                0x1 | 0x2 => {
                    if frame.fin {
                        return String::from_utf8(frame.payload)
                            .map_err(|err| format!("websocket text: {err}"));
                    }
                    self.fragments = Some(frame.payload);
                }
                0x0 => {
                    self.fragments
                        .as_mut()
                        .expect("validated continuation")
                        .extend_from_slice(&frame.payload);
                    if frame.fin {
                        let text = String::from_utf8(
                            self.fragments.take().expect("validated continuation"),
                        )
                        .map_err(|err| format!("websocket text: {err}"))?;
                        return Ok(text);
                    }
                }
                0x8 => {
                    let _ = self.send_frame(0x8, &[]).await;
                    return Err("websocket closed by peer".to_string());
                }
                0x9 => self.send_frame(0xA, &frame.payload).await?,
                _ => {}
            }
        }
    }
}

struct WsFrame {
    fin: bool,
    opcode: u8,
    payload: Vec<u8>,
}

fn encode_frame(opcode: u8, payload: &[u8], mask: &[u8; 4]) -> Result<Vec<u8>, String> {
    if payload.len() as u64 > MAX_MESSAGE_BYTES {
        return Err("websocket frame too large".to_string());
    }
    let mut frame = Vec::with_capacity(payload.len() + 14);
    frame.push(0x80 | opcode);
    match payload.len() {
        length if length < 126 => frame.push(0x80 | length as u8),
        length if length <= u16::MAX as usize => {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(length as u16).to_be_bytes());
        }
        length => {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(length as u64).to_be_bytes());
        }
    }
    frame.extend_from_slice(mask);
    let start = frame.len();
    frame.extend_from_slice(payload);
    for (index, byte) in frame[start..].iter_mut().enumerate() {
        *byte ^= mask[index % 4];
    }
    Ok(frame)
}

type FrameHeader = (bool, u8, Option<[u8; 4]>, u64, usize);

fn decode_frame_header(bytes: &[u8]) -> Result<Option<FrameHeader>, String> {
    if bytes.len() < 2 {
        return Ok(None);
    }
    if bytes[0] & 0x70 != 0 {
        return Err("websocket: reserved bits set".to_string());
    }
    let fin = bytes[0] & 0x80 != 0;
    let opcode = bytes[0] & 0x0f;
    if !matches!(opcode, 0x0 | 0x1 | 0x2 | 0x8 | 0x9 | 0xA) {
        return Err("websocket: unknown opcode".to_string());
    }
    let masked = bytes[1] & 0x80 != 0;
    let mut offset = 2usize;
    let length = match (bytes[1] & 0x7f) as u64 {
        126 => {
            if bytes.len() < 4 {
                return Ok(None);
            }
            offset = 4;
            u16::from_be_bytes([bytes[2], bytes[3]]) as u64
        }
        127 => {
            if bytes.len() < 10 {
                return Ok(None);
            }
            let mut word = [0u8; 8];
            word.copy_from_slice(&bytes[2..10]);
            offset = 10;
            u64::from_be_bytes(word)
        }
        value => value,
    };
    if opcode & 0x8 != 0 && (!fin || length > 125) {
        return Err("websocket: malformed control frame".to_string());
    }
    if length > MAX_MESSAGE_BYTES {
        return Err("websocket: message too large".to_string());
    }
    let mask = if masked {
        if bytes.len() < offset + 4 {
            return Ok(None);
        }
        let mask = [
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ];
        offset += 4;
        Some(mask)
    } else {
        None
    };
    Ok(Some((fin, opcode, mask, length, offset)))
}

async fn read_frame(stream: &mut TcpStream, fragmented: Option<usize>) -> Result<WsFrame, String> {
    let mut header = Vec::with_capacity(14);
    let (fin, opcode, mask, length, _) = loop {
        if let Some(parsed) = decode_frame_header(&header)? {
            break parsed;
        }
        let mut byte = [0u8; 1];
        stream
            .read_exact(&mut byte)
            .await
            .map_err(|err| format!("websocket read: {err}"))?;
        header.push(byte[0]);
        if header.len() > 14 {
            return Err("websocket: header too large".to_string());
        }
    };
    match (opcode, fragmented) {
        (0, None) => return Err("websocket: unexpected continuation".into()),
        (0, Some(n)) if n.saturating_add(length as usize) > MAX_MESSAGE_BYTES as usize => {
            return Err("websocket: message too large".into());
        }
        (1 | 2, Some(_)) => return Err("websocket: interrupted fragmented message".into()),
        _ => {}
    }
    let mut payload = Vec::new();
    let mut chunk = [0u8; 8192];
    while payload.len() < length as usize {
        let n = chunk.len().min(length as usize - payload.len());
        stream
            .read_exact(&mut chunk[..n])
            .await
            .map_err(|err| format!("websocket read: {err}"))?;
        payload.extend_from_slice(&chunk[..n]);
    }
    if let Some(mask) = mask {
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[index % 4];
        }
    }
    Ok(WsFrame {
        fin,
        opcode,
        payload,
    })
}

fn parse_ws_url(url: &str) -> Result<(String, u16, String), String> {
    let rest = url
        .strip_prefix("ws://")
        .ok_or_else(|| format!("unsupported DevTools url: {url}"))?;
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (
            host.to_string(),
            port.parse::<u16>()
                .map_err(|err| format!("bad DevTools port: {err}"))?,
        ),
        None => (authority.to_string(), 80),
    };
    Ok((host, port, path.to_string()))
}

fn accept_key(key: &str) -> String {
    let mut material = String::with_capacity(key.len() + 36);
    material.push_str(key);
    material.push_str("258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    base64_encode(&sha1(material.as_bytes()))
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut buf = [0u8; N];
    getrandom::fill(&mut buf).expect("OS RNG unavailable");
    buf
}

/// SHA-1, needed only for the WebSocket handshake.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut state: [u32; 5] = [
        0x6745_2301,
        0xefcd_ab89,
        0x98ba_dcfe,
        0x1032_5476,
        0xc3d2_e1f0,
    ];
    let mut message = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());

    for offset in (0..message.len()).step_by(64) {
        let chunk = &message[offset..offset + 64];
        let mut words = [0u32; 80];
        for (index, word) in words.iter_mut().take(16).enumerate() {
            *word = u32::from_be_bytes([
                chunk[index * 4],
                chunk[index * 4 + 1],
                chunk[index * 4 + 2],
                chunk[index * 4 + 3],
            ]);
        }
        for index in 16..80 {
            words[index] =
                (words[index - 3] ^ words[index - 8] ^ words[index - 14] ^ words[index - 16])
                    .rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = state;
        for (index, word) in words.iter().enumerate() {
            let (f, k) = match index {
                0..=19 => ((b & c) | ((!b) & d), 0x5a82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ed9_eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1b_bcdc),
                _ => (b ^ c ^ d, 0xca62_c1d6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
    }

    let mut digest = [0u8; 20];
    for (index, word) in state.iter().enumerate() {
        digest[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    digest
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let bytes = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let word = (u32::from(bytes[0]) << 16) | (u32::from(bytes[1]) << 8) | u32::from(bytes[2]);
        out.push(TABLE[(word >> 18) as usize & 0x3f] as char);
        out.push(TABLE[(word >> 12) as usize & 0x3f] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(word >> 6) as usize & 0x3f] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[word as usize & 0x3f] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn sha1_matches_known_vectors() {
        assert_eq!(hex(&sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(
            hex(&sha1(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            hex(&sha1(b"The quick brown fox jumps over the lazy dog")),
            "2fd4e1c67a2d28fced849ee1bb76e7391b93eb12"
        );
    }

    #[test]
    fn base64_matches_rfc4648() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[tokio::test]
    async fn websocket_rejects_invalid_continuations_before_reading_payload() {
        for fragmented in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut peer = TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            let (stream, _) = listener.accept().await.unwrap();
            let mut client = WsClient {
                stream,
                fragments: None,
            };
            if fragmented {
                peer.write_all(&[1, 1, b'x', 0x80, 127]).await.unwrap();
                peer.write_all(&MAX_MESSAGE_BYTES.to_be_bytes())
                    .await
                    .unwrap();
            } else {
                peer.write_all(&[0x80, 0]).await.unwrap();
            }
            peer.shutdown().await.unwrap();
            let err = client.recv().await.unwrap_err();
            assert!(
                err.contains(if fragmented {
                    "too large"
                } else {
                    "unexpected continuation"
                }),
                "{err}"
            );
        }
    }

    #[test]
    fn websocket_accept_key_is_rfc_example() {
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn client_frames_round_trip_with_masking() {
        let mask = [0x37, 0xfa, 0x21, 0x3d];
        let payload = b"{\"id\":1,\"method\":\"Browser.getVersion\"}";
        let frame = encode_frame(0x1, payload, &mask).expect("frame");
        let (fin, opcode, parsed_mask, length, offset) = decode_frame_header(&frame)
            .expect("header")
            .expect("complete header");
        assert!(fin);
        assert_eq!(opcode, 0x1);
        assert_eq!(parsed_mask, Some(mask));
        assert_eq!(length as usize, payload.len());
        let mut body = frame[offset..].to_vec();
        for (index, byte) in body.iter_mut().enumerate() {
            *byte ^= mask[index % 4];
        }
        assert_eq!(body, payload);
    }

    #[test]
    fn frames_use_extended_lengths() {
        let mask = [1u8, 2, 3, 4];
        let small = encode_frame(0x1, &[0u8; 200], &mask).expect("frame");
        let (_, _, _, length, _) = decode_frame_header(&small).unwrap().unwrap();
        assert_eq!(length, 200);
        let large = encode_frame(0x1, &[0u8; 70_000], &mask).expect("frame");
        let (_, _, _, length, _) = decode_frame_header(&large).unwrap().unwrap();
        assert_eq!(length, 70_000);
    }

    #[test]
    fn frame_header_detects_truncation_and_oversize() {
        assert!(decode_frame_header(&[0x81]).expect("partial").is_none());
        assert!(
            decode_frame_header(&[0x81, 0xfe, 0x00])
                .expect("partial")
                .is_none()
        );
        let mut oversized = vec![0x81, 0xff];
        oversized.extend_from_slice(&(MAX_MESSAGE_BYTES + 1).to_be_bytes());
        assert!(decode_frame_header(&oversized).is_err());
        // A masked frame whose mask bytes have not arrived yet is still incomplete.
        assert!(
            decode_frame_header(&[0x81, 0xfc])
                .expect("partial mask")
                .is_none()
        );
        // Control frames must stay unfragmented and short.
        assert!(decode_frame_header(&[0x09, 0x7e, 0x00, 0xc8]).is_err());
        assert!(decode_frame_header(&[0x09, 0x05]).is_err());
    }

    #[test]
    fn ws_url_parsing_requires_ws_scheme() {
        assert_eq!(
            parse_ws_url("ws://127.0.0.1:9222/devtools/browser/abc").unwrap(),
            (
                "127.0.0.1".to_string(),
                9222,
                "/devtools/browser/abc".to_string()
            )
        );
        assert!(parse_ws_url("wss://example.test/x").is_err());
        assert!(parse_ws_url("ws://127.0.0.1:oops/x").is_err());
    }

    #[test]
    fn storage_state_round_trips_with_local_storage() {
        let dir = std::env::temp_dir().join(format!("rc-cdp-state-{}", random_hex(6)));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("state.json");
        let state = StorageState {
            cookies: vec![StorageCookie {
                name: "sid".into(),
                value: "a b\"c".into(),
                domain: ".example.test".into(),
                path: "/".into(),
                expires: 1_900_000_000.75,
                http_only: true,
                secure: true,
                same_site: Some("Lax".into()),
            }],
            origins: vec![StorageOrigin {
                origin: "https://example.test".into(),
                local_storage: vec![("token".into(), "xyz".into())],
            }],
        };
        save_storage_state(&path, &state).expect("save");
        assert_eq!(load_storage_state(&path).expect("load"), state);
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(text.contains("\"localStorage\": ["));
        assert!(text.contains("\"name\": \"token\""));
        assert!(!text.contains(".tmp"), "temp file must be renamed away");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).expect("meta").permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn storage_state_refuses_symlinks() {
        let dir = std::env::temp_dir().join(format!("rc-cdp-link-{}", random_hex(6)));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let target = dir.join("real.json");
        std::fs::write(&target, "{\"cookies\":[],\"origins\":[]}").expect("write");
        let link = dir.join("link.json");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        assert!(load_storage_state(&link).is_err());
        assert!(save_storage_state(&link, &StorageState::default()).is_err());
        assert!(load_storage_state(&target).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn storage_state_reads_playwright_shape() {
        let dir = std::env::temp_dir().join(format!("rc-cdp-read-{}", random_hex(6)));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("state.json");
        std::fs::write(
            &path,
            r#"{"cookies":[{"name":"a","value":"b","domain":"x.test","path":"/","expires":-1,"httpOnly":false,"secure":false,"sameSite":"None"}],"origins":[{"origin":"https://x.test","localStorage":[{"name":"k","value":"v"}]}]}"#,
        )
        .expect("write");
        let state = load_storage_state(&path).expect("load");
        assert_eq!(state.cookies.len(), 1);
        assert_eq!(state.cookies[0].same_site.as_deref(), Some("None"));
        assert_eq!(
            state.local_storage_for("https://x.test"),
            &[("k".to_string(), "v".to_string())]
        );
        assert!(state.local_storage_for("https://other.test").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cookie_seeding_omits_session_expiry() {
        let cookie = StorageCookie {
            name: "a".into(),
            value: "b".into(),
            domain: "x.test".into(),
            path: String::new(),
            expires: -1.0,
            http_only: false,
            secure: true,
            same_site: Some("Bogus".into()),
        };
        let params = storage_cookie_param(&cookie);
        assert_eq!(params["path"], Value::String("/".into()));
        assert!(params.get("expires").is_none());
        assert!(params.get("sameSite").is_none());
        let expiring = StorageCookie {
            expires: 1_900_000_000.0,
            same_site: Some("Strict".into()),
            ..cookie
        };
        let params = storage_cookie_param(&expiring);
        assert!(params.get("expires").is_some());
        assert_eq!(params["sameSite"], Value::String("Strict".into()));
    }

    #[test]
    fn cookie_header_parsing_skips_junk() {
        assert_eq!(
            parse_cookie_header("sid=abc; theme = dark ; broken; =123"),
            vec![
                ("sid".to_string(), "abc".to_string()),
                ("theme".to_string(), "dark".to_string())
            ]
        );
    }

    #[test]
    fn clearance_prefers_longest_lived_waf_cookie() {
        let now = now_unix();
        let cookies = vec![
            StorageCookie {
                name: "cf_clearance".into(),
                value: "short".into(),
                expires: (now + 60) as f64,
                ..Default::default()
            },
            StorageCookie {
                name: "cf_clearance".into(),
                value: "long".into(),
                expires: (now + 3600) as f64,
                ..Default::default()
            },
            StorageCookie {
                name: "theme".into(),
                value: "dark".into(),
                expires: (now + 7200) as f64,
                ..Default::default()
            },
        ];
        let (header, ttl) = clearance(&cookies);
        assert_eq!(header.as_deref(), Some("cf_clearance=long"));
        assert!(ttl > 3500 && ttl <= 3600, "{ttl}");
        assert_eq!(clearance(&[]).0, None);
    }

    #[test]
    fn shingles_are_deterministic_and_drift_sensitive() {
        let page = "product 42 price 1200 yen available in store";
        assert_eq!(compute_shingles(page), compute_shingles(page));
        assert_eq!(
            shingle_containment(&compute_shingles(page), &compute_shingles(page)),
            1.0
        );
        let drifted = "completely different content about shipping and returns";
        assert!(shingle_containment(&compute_shingles(page), &compute_shingles(drifted)) < 0.6);
        assert_eq!(shingle_containment(&[], &compute_shingles(page)), 0.0);
        assert!(compute_shingles("").is_empty());
    }

    #[test]
    fn shingle_sketch_is_bounded_and_sorted() {
        let long = (0..5_000)
            .map(|n| format!("token{n}"))
            .collect::<Vec<_>>()
            .join(" ");
        let shingles = compute_shingles(&long);
        assert!(!shingles.is_empty());
        assert!(shingles.len() <= SHINGLE_SKETCH);
        assert!(shingles.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn api_url_filter_rejects_private_hosts() {
        assert!(is_public_api_url("https://api.example.com/v1/items"));
        assert!(!is_public_api_url("http://127.0.0.1:3000/api"));
        assert!(!is_public_api_url("http://localhost/api"));
        assert!(!is_public_api_url("http://[::ffff:127.0.0.1]/api"));
        assert!(!is_public_api_url("http://100.64.0.1/api"));
        assert!(!is_public_api_url("http://192.168.1.4/api"));
        assert!(!is_public_api_url("ftp://example.com/api"));
        assert!(!is_public_api_url("not a url"));
    }

    #[test]
    fn pause_policy_blocks_metadata_endpoints() {
        let mut opts = CdpFetchOpts::new("https://example.test/page", BrowserScreen::Headless);
        let policy = RequestPolicy::new(&opts);
        assert!(policy.intercepts_all());
        assert!(policy.allows("https://example.test/api/items"));
        assert!(policy.allows("data:text/html,<h1>hi</h1>"));
        assert!(!policy.allows("http://169.254.169.254/latest/meta-data/"));
        assert!(!policy.allows("http://127.0.0.1:8080/admin"));
        assert!(!policy.allows("http://192.168.1.4/"));
        assert!(!policy.allows("file:///etc/passwd"));

        // Private crawls keep the same interception so headers stay scoped.
        opts.public_only = false;
        opts.extra_headers = vec![("Authorization".into(), "Bearer secret".into())];
        let policy = RequestPolicy::new(&opts);
        assert!(policy.allows("http://127.0.0.1:8080/"));
        assert!(policy.intercepts_all());
        opts.extra_headers.clear();
        assert!(!RequestPolicy::new(&opts).intercepts_all());
    }

    #[test]
    fn extra_headers_only_reach_the_target_origin() {
        let mut opts = CdpFetchOpts::new("https://example.test/page", BrowserScreen::Headless);
        opts.extra_headers = vec![("X-Token".into(), "s3cret".into())];
        let policy = RequestPolicy::new(&opts);
        let attached = policy.headers_for("https://example.test/api");
        assert_eq!(
            attached,
            Some(&[("X-Token".to_string(), "s3cret".to_string())][..])
        );
        // Any scheme, host, or port change drops the headers.
        assert!(policy.headers_for("https://other.test/api").is_none());
        assert!(policy.headers_for("http://example.test/api").is_none());
        assert!(
            policy
                .headers_for("https://example.test:8443/api")
                .is_none()
        );

        let request = json!({ "headers": { "user-agent": "UA", "x-token": "stale" } });
        let merged = merge_headers(Some(&request), attached.unwrap()).expect("merged headers");
        assert!(merged.contains(&json!({ "name": "user-agent", "value": "UA" })));
        assert!(merged.contains(&json!({ "name": "X-Token", "value": "s3cret" })));
        assert!(
            !merged
                .iter()
                .any(|header| header["value"] == json!("stale"))
        );
        // An empty header map must not be overridden blindly.
        let bare = json!({ "headers": {} });
        assert!(merge_headers(Some(&bare), attached.unwrap()).is_none());
        assert!(merge_headers(None, attached.unwrap()).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn storage_state_writes_owner_only_without_temp_files() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("rc-cdp-state-{}", random_hex(6)));
        std::fs::create_dir_all(&dir).expect("dir");
        let target = dir.join("state.json");
        save_storage_state(&target, &StorageState::default()).expect("save");
        let mode = std::fs::metadata(&target)
            .expect("meta")
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "state must be owner-only from creation"
        );
        assert!(load_storage_state(&target).is_ok());
        let leftover: Vec<_> = std::fs::read_dir(&dir)
            .expect("listing")
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftover.is_empty(), "atomic write must not leave temps");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn document_response_reads_status_and_mime() {
        let events = vec![
            json!({"method":"Network.responseReceived","params":{"type":"XHR","response":{"status":200,"mimeType":"application/json"}}}),
            json!({"method":"Network.responseReceived","params":{"type":"Document","response":{"status":404,"mimeType":"text/html"}}}),
        ];
        assert_eq!(document_response(&events), (404, "text/html".to_string()));
        assert_eq!(document_response(&[]), (0, String::new()));
    }

    #[test]
    fn local_storage_seed_is_scoped_to_the_origin() {
        let state = StorageState {
            cookies: Vec::new(),
            origins: vec![StorageOrigin {
                origin: "https://x.test".into(),
                local_storage: vec![("token".into(), "v\"1".into())],
            }],
        };
        let mut state = state;
        state.origins.push(StorageOrigin {
            origin: "https://x.test:8443".into(),
            local_storage: vec![("secret".into(), "unrelated".into())],
        });
        let script = local_storage_seed(&state, "https://x.test/path");
        assert!(!script.contains("unrelated"));
        assert!(script.contains("location.origin"));
        assert!(script.contains("localStorage.setItem"));
        assert!(script.contains("v\\\"1"));
    }

    #[test]
    fn discover_chrome_uses_explicit_path_only_when_executable() {
        let exe = std::env::current_exe().expect("current exe");
        assert_eq!(
            discover_chrome(Some(exe.to_str().expect("utf8 path"))),
            Some(exe.clone())
        );
        assert!(discover_chrome(Some("/nonexistent/chrome")).is_none());
        assert!(discover_chrome(Some("/tmp")).is_none());
    }

    #[test]
    fn fetch_options_default_to_public_headless() {
        let opts = CdpFetchOpts::new("https://example.test/", BrowserScreen::Headless);
        assert!(opts.public_only);
        assert!(!opts.by_hand);
        assert!(!opts.observe_apis);
        assert_eq!(opts.timeout_ms, DEFAULT_TIMEOUT_MS);
        let round_trip: CdpFetchOpts =
            serde_json::from_str(&serde_json::to_string(&opts).expect("encode")).expect("decode");
        assert_eq!(round_trip, opts);
    }

    #[test]
    fn result_round_trips_over_json() {
        let result = CdpFetchResult {
            html: "<html></html>".into(),
            final_url: "https://example.test/".into(),
            status: 200,
            content_type: "text/html".into(),
            elapsed_ms: 42,
            user_agent: "UA".into(),
            clearance_cookie: Some("cf_clearance=abc".into()),
            clearance_ttl_secs: 60,
            exported_state: Some(StorageState::default()),
            observed_apis: vec![ObservedApi {
                url: "https://example.test/api".into(),
                content_type: "application/json".into(),
                body: "{}".into(),
                shingles: vec![1, 2, 3],
            }],
        };
        let encoded = serde_json::to_string(&result).expect("encode");
        assert_eq!(
            serde_json::from_str::<CdpFetchResult>(&encoded).expect("decode"),
            result
        );
    }

    /// Decisions the client made for paused requests.
    #[derive(Default)]
    struct PauseLog {
        failed: Vec<String>,
        continued: Vec<(String, Vec<(String, String)>)>,
    }

    /// Serves one WebSocket connection that answers a scripted CDP session.
    async fn mock_devtools(
        port_out: tokio::sync::oneshot::Sender<u16>,
        pauses: std::sync::Arc<std::sync::Mutex<PauseLog>>,
        methods: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let _ = port_out.send(port);

        let (mut stream, _) = listener.accept().await.expect("accept");
        let mut head = Vec::new();
        loop {
            let mut byte = [0u8; 1];
            stream.read_exact(&mut byte).await.expect("handshake read");
            head.push(byte[0]);
            if head.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        let head = String::from_utf8_lossy(&head).to_string();
        let key = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("sec-websocket-key")
                    .then(|| value.trim().to_string())
            })
            .expect("client key");
        let reply = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
            accept_key(&key)
        );
        stream.write_all(reply.as_bytes()).await.expect("upgrade");

        let mut events: Vec<Value> = Vec::new();
        loop {
            let frame = match read_frame(&mut stream, None).await {
                Ok(frame) => frame,
                Err(_) => return,
            };
            if frame.opcode == 0x8 {
                return;
            }
            if frame.opcode != 0x1 {
                continue;
            }
            let Ok(message) = serde_json::from_slice::<Value>(&frame.payload) else {
                continue;
            };
            let id = message.get("id").and_then(Value::as_u64).unwrap_or(0);
            let method = message
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            methods.lock().expect("methods").push(method.clone());
            let expression = params
                .get("expression")
                .and_then(Value::as_str)
                .unwrap_or("");

            let result = match method.as_str() {
                "Target.createBrowserContext" => {
                    assert_eq!(params["proxyBypassList"], "<-loopback>");
                    assert!(
                        params["proxyServer"]
                            .as_str()
                            .unwrap()
                            .starts_with("http://127.0.0.1:")
                    );
                    json!({ "browserContextId": "ctx-1" })
                }
                "Target.createTarget" => json!({ "targetId": "target-1" }),
                "Target.attachToTarget" => json!({ "sessionId": "session-1" }),
                "Page.navigate" => {
                    let url = params
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    events = vec![
                        json!({"method":"Network.responseReceived","params":{"type":"Document","requestId":"doc","response":{"url":url,"status":200,"mimeType":"text/html"}}}),
                        json!({"method":"Fetch.requestPaused","params":{"requestId":"img-1","resourceType":"Image",
                            "request":{"url":"https://example.test/logo.png","headers":{"user-agent":"MockUA/1.0"}}}}),
                        json!({"method":"Fetch.requestPaused","params":{"requestId":"doc-1","resourceType":"Document",
                            "request":{"url":url,"headers":{"user-agent":"MockUA/1.0"}}}}),
                        json!({"method":"Fetch.requestPaused","params":{"requestId":"cdn-1","resourceType":"Script",
                            "request":{"url":"https://cdn.tracker.test/beacon.js","headers":{"user-agent":"MockUA/1.0"}}}}),
                        json!({"method":"Fetch.requestPaused","params":{"requestId":"ssrf-1","resourceType":"XHR",
                            "request":{"url":"http://169.254.169.254/latest/meta-data/","headers":{}}}}),
                        json!({"method":"Network.responseReceived","params":{"type":"XHR","requestId":"api-1","response":{"url":"https://example.test/api/items","status":200,"mimeType":"application/json"}}}),
                        json!({"method":"Page.loadEventFired","params":{"timestamp":1.0}}),
                    ];
                    json!({ "frameId": "frame-1", "loaderId": "loader-1" })
                }
                "Runtime.evaluate" => {
                    let value = if expression.contains("outerHTML.length") {
                        json!(1234)
                    } else if expression.starts_with("document.querySelector")
                        || expression.contains("body.innerText")
                    {
                        json!(true)
                    } else if expression.contains("outerHTML") {
                        json!("<html><body><h1>hi</h1></body></html>")
                    } else if expression == "location.href" {
                        json!("https://example.test/page")
                    } else if expression == "location.origin" {
                        json!("https://example.test")
                    } else if expression.contains("localStorage") {
                        json!("{\"token\":\"abc\"}")
                    } else if expression.contains("navigator.userAgent") {
                        json!("MockUA/1.0")
                    } else {
                        json!(Value::Null)
                    };
                    json!({ "result": { "type": "string", "value": value } })
                }
                "Storage.getCookies" => json!({
                    "cookies": [
                        { "name": "cf_clearance", "value": "abc123", "domain": ".example.test", "path": "/",
                          "expires": (now_unix() + 600) as f64, "httpOnly": true, "secure": true, "sameSite": "Lax" },
                        { "name": "theme", "value": "dark", "domain": ".example.test", "path": "/", "expires": -1 },
                    ]
                }),
                "Network.getResponseBody" => {
                    json!({ "body": "{\"ok\":true}", "base64Encoded": false })
                }
                "Fetch.failRequest" => {
                    let id = params
                        .get("requestId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    pauses.lock().expect("pauses").failed.push(id);
                    json!({})
                }
                "Fetch.continueRequest" => {
                    let id = params
                        .get("requestId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let headers = params
                        .get("headers")
                        .and_then(Value::as_array)
                        .map(|list| {
                            list.iter()
                                .filter_map(|header| {
                                    Some((
                                        header.get("name")?.as_str()?.to_string(),
                                        header.get("value")?.as_str()?.to_string(),
                                    ))
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    pauses.lock().expect("pauses").continued.push((id, headers));
                    json!({})
                }
                _ => json!({}),
            };

            let mut response = json!({ "id": id, "result": result });
            if let Some(session) = message.get("sessionId") {
                response["sessionId"] = session.clone();
            }
            write_server_frame(&mut stream, &response).await;
            for event in std::mem::take(&mut events) {
                write_server_frame(&mut stream, &event).await;
            }
        }
    }

    async fn write_server_frame(stream: &mut tokio::net::TcpStream, value: &Value) {
        let payload = serde_json::to_vec(value).expect("encode");
        let mut frame = Vec::with_capacity(payload.len() + 10);
        frame.push(0x81);
        match payload.len() {
            length if length < 126 => frame.push(length as u8),
            length if length <= u16::MAX as usize => {
                frame.push(126);
                frame.extend_from_slice(&(length as u16).to_be_bytes());
            }
            length => {
                frame.push(127);
                frame.extend_from_slice(&(length as u64).to_be_bytes());
            }
        }
        frame.extend_from_slice(&payload);
        stream.write_all(&frame).await.expect("write frame");
    }

    #[tokio::test]
    async fn fetch_pipeline_runs_against_a_mock_devtools_server() {
        let pauses = std::sync::Arc::new(std::sync::Mutex::new(PauseLog::default()));
        let methods = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (port_tx, port_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(mock_devtools(
            port_tx,
            std::sync::Arc::clone(&pauses),
            std::sync::Arc::clone(&methods),
        ));
        let port = port_rx.await.expect("port");

        let mut client =
            CdpClient::connect(&format!("ws://127.0.0.1:{port}/devtools/browser/mock"))
                .await
                .expect("connect");

        let mut state = StorageState {
            cookies: vec![StorageCookie {
                name: "sid".into(),
                value: "cookie-value".into(),
                domain: ".example.test".into(),
                path: "/".into(),
                expires: 0.0,
                http_only: true,
                secure: true,
                same_site: None,
            }],
            origins: vec![StorageOrigin {
                origin: "https://example.test".into(),
                local_storage: vec![("seed".into(), "1".into())],
            }],
        };
        let mut opts = CdpFetchOpts::new("https://example.test/page", BrowserScreen::Headless);
        opts.proxy = Some("socks5h://upstream.test:1080".into());
        opts.storage_state = Some(std::mem::take(&mut state));
        opts.wait_for = Some("h1".into());
        opts.observe_apis = true;
        opts.extra_headers = vec![("X-Test".into(), "1".into())];
        opts.extra_cookie = Some("extra=1".into());
        opts.timeout_ms = 10_000;

        let result = fetch_with_client(&mut client, &opts, None)
            .await
            .expect("fetch");
        assert!(result.html.contains("<h1>hi</h1>"), "{}", result.html);
        assert_eq!(result.final_url, "https://example.test/page");
        assert_eq!(result.status, 200);
        assert_eq!(result.content_type, "text/html");
        assert_eq!(result.user_agent, "MockUA/1.0");
        assert_eq!(
            result.clearance_cookie.as_deref(),
            Some("cf_clearance=abc123")
        );
        assert!(result.clearance_ttl_secs > 500 && result.clearance_ttl_secs <= 600);

        let exported = result.exported_state.expect("exported state");
        assert_eq!(exported.cookies.len(), 2);
        assert_eq!(
            exported.local_storage_for("https://example.test"),
            &[("token".to_string(), "abc".to_string())]
        );

        assert_eq!(result.observed_apis.len(), 1);
        let api = &result.observed_apis[0];
        assert_eq!(api.url, "https://example.test/api/items");
        assert_eq!(api.content_type, "application/json");
        assert!(api.body.contains("ok"));
        assert!(!api.shingles.is_empty());

        let log = pauses.lock().expect("pauses");
        assert_eq!(
            log.failed,
            vec!["img-1".to_string(), "ssrf-1".to_string()],
            "heavy media and private-address requests must be failed, not fetched"
        );
        let continued = |id: &str| {
            log.continued
                .iter()
                .find(|(request_id, _)| request_id == id)
                .map(|(_, headers)| headers.clone())
                .unwrap_or_else(|| panic!("{id} was never continued"))
        };
        let same_origin = continued("doc-1");
        assert!(
            same_origin.contains(&("X-Test".to_string(), "1".to_string())),
            "target-origin requests carry the extra headers: {same_origin:?}"
        );
        assert!(
            same_origin.contains(&("user-agent".to_string(), "MockUA/1.0".to_string())),
            "continuing must preserve the original request headers: {same_origin:?}"
        );
        let cross_origin = continued("cdn-1");
        assert!(
            !cross_origin.iter().any(|(name, _)| name == "X-Test"),
            "cross-origin requests never see the extra headers: {cross_origin:?}"
        );
        drop(log);

        let seen = methods.lock().expect("methods").clone();
        for required in [
            "Target.createBrowserContext",
            "Target.createTarget",
            "Target.attachToTarget",
            "Page.enable",
            "Network.enable",
            "Fetch.enable",
            "Storage.setCookies",
            "Fetch.continueRequest",
            "Network.setCookie",
            "Page.addScriptToEvaluateOnNewDocument",
            "Page.navigate",
            "Storage.getCookies",
            "Network.getResponseBody",
            "Target.disposeBrowserContext",
        ] {
            assert!(
                seen.iter().any(|method| method == required),
                "missing {required}"
            );
        }
        assert!(
            !seen
                .iter()
                .any(|method| method == "Network.setExtraHTTPHeaders"),
            "extra headers must never be installed globally"
        );
        server.abort();
    }

    #[tokio::test]
    async fn live_fetch_runs_when_a_browser_is_available() {
        if std::env::var_os("RUSTCRAWL_LIVE_CDP").is_none() {
            return;
        }
        let Ok(mut chrome) = ChromeInstance::launch(None, BrowserScreen::Headless).await else {
            return;
        };
        let mut opts = CdpFetchOpts::new("data:text/html,<h1>hello</h1>", BrowserScreen::Headless);
        opts.timeout_ms = 20_000;
        opts.observe_apis = true;
        let result = chrome.fetch(&opts).await.expect("fetch");
        assert!(result.html.contains("hello"), "{}", result.html);
        chrome.shutdown().await;
    }
}
