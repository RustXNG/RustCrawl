//! Shared background Chrome daemon over a Unix domain socket.
//!
//! One daemon serves every process of the same user, which keeps a warm browser
//! instead of paying a cold start per fetch. A `flock`-guarded lock file makes
//! startup race-free and lets a stale socket be reclaimed safely.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::cdp::{CdpFetchOpts, CdpFetchResult, ChromeInstance};

#[cfg(target_os = "linux")]
use tokio::net::UnixStream;

/// The daemon exits after this long without a request.
pub const IDLE_EXIT_SECS: u64 = 60;
/// Private memory above which the browser is recycled.
pub const MAX_PSS_BYTES: u64 = 384 * 1024 * 1024;
/// Longest accepted protocol line, in bytes.
const MAX_LINE_BYTES: usize = 48 * 1024 * 1024;
const WORKER_ARG: &str = "__rustcrawl-chrome-daemon";
const LOCK_FD_ENV: &str = "RUSTCRAWL_DAEMON_LOCK_FD";
const SOCKET_NAME: &str = "rustcrawl-chrome.sock";

/// Counters and resource use of a live daemon.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub pid: i32,
    pub uptime_ms: u64,
    /// Fetches running right now.
    pub fetching: u32,
    /// Fetches finished successfully.
    pub served: u64,
    /// Browser restarts caused by memory pressure.
    pub recycled: u64,
    /// Proportional set size of the browser process tree.
    pub pss_bytes: u64,
}

impl DaemonStatus {
    /// Returns the browser memory use in mebibytes.
    pub fn pss_mib(&self) -> f64 {
        self.pss_bytes as f64 / (1024.0 * 1024.0)
    }
}

/// One request over the socket.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "call", rename_all = "snake_case")]
pub enum DaemonCall {
    Status,
    Stop,
    Fetch(Box<CdpFetchOpts>),
}

/// One reply over the socket.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case")]
pub enum DaemonReply {
    Status(DaemonStatus),
    Stopped,
    FetchOk(Box<CdpFetchResult>),
    FetchErr { message: String },
}

/// Returns the socket path, preferring the user's private runtime directory.
pub fn default_socket_path() -> PathBuf {
    #[cfg(target_os = "linux")]
    {
        if let Some(dir) = private_runtime_dir() {
            return dir.join(SOCKET_NAME);
        }
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        let dir = PathBuf::from(format!("/tmp/rustcrawl-daemon-{}", current_uid()));
        let _ = std::fs::DirBuilder::new().mode(0o700).create(&dir);
        if dir
            .symlink_metadata()
            .is_ok_and(|m| m.is_dir() && m.uid() == current_uid() && m.mode() & 0o7777 == 0o700)
        {
            return dir.join(SOCKET_NAME);
        }
        // Fail closed without changing the public path API.
        PathBuf::from("/dev/null").join(SOCKET_NAME)
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::env::temp_dir().join(SOCKET_NAME)
    }
}

#[cfg(unix)]
fn current_uid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// Returns `$XDG_RUNTIME_DIR` only when nobody else can reach it.
#[cfg(unix)]
pub(crate) fn private_runtime_dir() -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
    if !dir.is_absolute() {
        return None;
    }
    let meta = std::fs::symlink_metadata(&dir).ok()?;
    if !meta.is_dir() || meta.uid() != current_uid() || meta.mode() & 0o077 != 0 {
        return None;
    }
    Some(dir)
}

/// Fetches through the daemon, starting it when needed.
#[cfg(target_os = "linux")]
pub async fn fetch_via_daemon(opts: &CdpFetchOpts) -> Result<CdpFetchResult, String> {
    let socket = default_socket_path();
    let call = DaemonCall::Fetch(Box::new(opts.clone()));
    let budget = Duration::from_millis(opts.timeout_ms.saturating_add(15_000));
    match request_at(&socket, &call, budget).await {
        Ok(DaemonReply::FetchOk(result)) => return Ok(*result),
        Ok(DaemonReply::FetchErr { message }) => return Err(message),
        Ok(other) => return Err(format!("daemon: unexpected reply {other:?}")),
        Err(_) => {}
    }
    if !start_worker(&socket).await {
        return Err("daemon unavailable".to_string());
    }
    match request_at(&socket, &call, budget).await {
        Ok(DaemonReply::FetchOk(result)) => Ok(*result),
        Ok(DaemonReply::FetchErr { message }) => Err(message),
        Ok(other) => Err(format!("daemon: unexpected reply {other:?}")),
        Err(err) => Err(format!("daemon unavailable: {err}")),
    }
}

/// Returns the daemon status, or `None` when no daemon is answering.
#[cfg(target_os = "linux")]
pub async fn daemon_status() -> Option<DaemonStatus> {
    match request_at(
        &default_socket_path(),
        &DaemonCall::Status,
        Duration::from_secs(3),
    )
    .await
    {
        Ok(DaemonReply::Status(status)) => Some(status),
        _ => None,
    }
}

/// Stops the daemon. Returns `false` when it was not running.
#[cfg(target_os = "linux")]
pub async fn daemon_stop() -> Result<bool, String> {
    match request_at(
        &default_socket_path(),
        &DaemonCall::Stop,
        Duration::from_secs(5),
    )
    .await
    {
        Ok(DaemonReply::Stopped) => Ok(true),
        Ok(other) => Err(format!("daemon: unexpected reply {other:?}")),
        Err(_) => Ok(false),
    }
}

/// Runs the daemon until it is stopped or idles out.
#[cfg(target_os = "linux")]
pub async fn run_daemon_worker(socket_path: PathBuf) -> Result<(), String> {
    use tokio::net::UnixListener;

    let _lock = adopt_lock(&socket_path)?;
    // The lock is held, so any existing socket file belongs to a dead daemon.
    let _ = std::fs::remove_file(&socket_path);
    let listener = UnixListener::bind(&socket_path)
        .map_err(|err| format!("daemon bind {}: {err}", socket_path.display()))?;
    set_socket_mode(&socket_path)?;

    let permits = Arc::new(tokio::sync::Semaphore::new(32));
    let state = Arc::new(DaemonState::new());
    let (stop_tx, mut stop_rx) = tokio::sync::mpsc::channel::<()>(4);
    let mut tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    let outcome = loop {
        tokio::select! {
            accepted = tokio::time::timeout(Duration::from_secs(IDLE_EXIT_SECS), listener.accept()) => {
                match accepted {
                    Ok(Ok((stream, _))) => {
                        if !peer_is_owner(&stream) {
                            continue;
                        }
                        let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else { continue };
                        let state = Arc::clone(&state);
                        let stop = stop_tx.clone();
                        tasks.push(tokio::spawn(async move {
                            let _permit = permit;
                            serve(stream, state, stop).await;
                        }));
                        tasks.retain(|task| !task.is_finished());
                    }
                    Ok(Err(err)) => break Err(format!("daemon accept: {err}")),
                    Err(_) => {
                        if state.fetching.load(Ordering::Relaxed) == 0 {
                            break Ok(());
                        }
                    }
                }
            }
            _ = stop_rx.recv() => break Ok(()),
        }
    };
    drop(listener);
    let _ = std::fs::remove_file(&socket_path);
    for task in tasks {
        task.abort();
    }
    outcome
}

#[cfg(not(target_os = "linux"))]
pub async fn fetch_via_daemon(_opts: &CdpFetchOpts) -> Result<CdpFetchResult, String> {
    Err("daemon unsupported".to_string())
}

#[cfg(not(target_os = "linux"))]
pub async fn daemon_status() -> Option<DaemonStatus> {
    None
}

#[cfg(not(target_os = "linux"))]
pub async fn daemon_stop() -> Result<bool, String> {
    Err("daemon unsupported".to_string())
}

#[cfg(not(target_os = "linux"))]
pub async fn run_daemon_worker(_socket_path: PathBuf) -> Result<(), String> {
    Err("daemon unsupported".to_string())
}

#[cfg(target_os = "linux")]
struct DaemonState {
    pid: i32,
    started: Instant,
    fetching: AtomicU32,
    served: AtomicU64,
    recycled: AtomicU64,
    pss_bytes: AtomicU64,
    chrome: tokio::sync::Mutex<Option<ChromeInstance>>,
}

#[cfg(target_os = "linux")]
impl DaemonState {
    fn new() -> Self {
        Self {
            pid: std::process::id() as i32,
            started: Instant::now(),
            fetching: AtomicU32::new(0),
            served: AtomicU64::new(0),
            recycled: AtomicU64::new(0),
            pss_bytes: AtomicU64::new(0),
            chrome: tokio::sync::Mutex::new(None),
        }
    }

    fn status(&self) -> DaemonStatus {
        DaemonStatus {
            pid: self.pid,
            uptime_ms: self.started.elapsed().as_millis() as u64,
            fetching: self.fetching.load(Ordering::Relaxed),
            served: self.served.load(Ordering::Relaxed),
            recycled: self.recycled.load(Ordering::Relaxed),
            pss_bytes: self.pss_bytes.load(Ordering::Relaxed),
        }
    }
}

/// Handles one connection; returns `true` when the daemon should stop.
#[cfg(target_os = "linux")]
async fn serve(
    stream: tokio::net::UnixStream,
    state: Arc<DaemonState>,
    stop: tokio::sync::mpsc::Sender<()>,
) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = Vec::new();
    loop {
        line.clear();
        let mut limited = (&mut reader).take((MAX_LINE_BYTES + 1) as u64);
        match tokio::time::timeout(
            Duration::from_secs(60),
            limited.read_until(b'\n', &mut line),
        )
        .await
        {
            Ok(Ok(n)) if n > 0 => {}
            _ => return,
        }
        if line.len() > MAX_LINE_BYTES {
            let reply = DaemonReply::FetchErr {
                message: "daemon: request too large".to_string(),
            };
            let _ = write_half.write_all(&encode_line(&reply)).await;
            return;
        }
        let call: DaemonCall = match serde_json::from_slice(&line) {
            Ok(call) => call,
            Err(err) => {
                let reply = DaemonReply::FetchErr {
                    message: format!("daemon: bad request: {err}"),
                };
                let _ = write_half.write_all(&encode_line(&reply)).await;
                continue;
            }
        };
        let stop_requested = matches!(call, DaemonCall::Stop);
        let reply = match call {
            DaemonCall::Status => DaemonReply::Status(state.status()),
            DaemonCall::Stop => DaemonReply::Stopped,
            DaemonCall::Fetch(opts) => match run_fetch(&state, &opts).await {
                Ok(result) => DaemonReply::FetchOk(Box::new(result)),
                Err(message) => DaemonReply::FetchErr { message },
            },
        };
        if write_half.write_all(&encode_line(&reply)).await.is_err() {
            return;
        }
        if stop_requested {
            let _ = stop.send(()).await;
            return;
        }
    }
}

#[cfg(target_os = "linux")]
fn encode_line(reply: &DaemonReply) -> Vec<u8> {
    let mut line = match serde_json::to_vec(reply) {
        Ok(mut line) => {
            line.push(b'\n');
            line
        }
        Err(err) => {
            format!("{{\"reply\":\"fetch_err\",\"message\":\"encode: {err}\"}}\n").into_bytes()
        }
    };
    line.shrink_to_fit();
    line
}

#[cfg(target_os = "linux")]
async fn run_fetch(state: &DaemonState, opts: &CdpFetchOpts) -> Result<CdpFetchResult, String> {
    state.fetching.fetch_add(1, Ordering::Relaxed);
    let result = run_fetch_inner(state, opts).await;
    state.fetching.fetch_sub(1, Ordering::Relaxed);
    if result.is_ok() {
        state.served.fetch_add(1, Ordering::Relaxed);
    }
    result
}

#[cfg(target_os = "linux")]
async fn run_fetch_inner(
    state: &DaemonState,
    opts: &CdpFetchOpts,
) -> Result<CdpFetchResult, String> {
    let mut slot = state.chrome.lock().await;
    let mut needs_browser = true;
    if let Some(chrome) = slot.as_mut() {
        let pss = chrome.pid().map_or(0, tree_pss);
        state.pss_bytes.store(pss, Ordering::Relaxed);
        if chrome.screen() == opts.screen && pss <= MAX_PSS_BYTES {
            needs_browser = false;
        }
    }
    if needs_browser {
        if let Some(mut stale) = slot.take() {
            stale.shutdown().await;
            state.recycled.fetch_add(1, Ordering::Relaxed);
        }
        let chrome = ChromeInstance::launch(opts.chrome_path.as_deref(), opts.screen).await?;
        state
            .pss_bytes
            .store(chrome.pid().map_or(0, tree_pss), Ordering::Relaxed);
        *slot = Some(chrome);
    }
    let chrome = slot.as_mut().expect("browser launched above");
    match chrome.fetch(opts).await {
        Ok(result) => {
            state
                .pss_bytes
                .store(chrome.pid().map_or(0, tree_pss), Ordering::Relaxed);
            Ok(result)
        }
        Err(err) => {
            // Drop the browser so the next fetch starts from a clean process.
            if let Some(mut dead) = slot.take() {
                dead.shutdown().await;
            }
            Err(err)
        }
    }
}

/// Sends one request and reads one reply from `socket`.
#[cfg(target_os = "linux")]
async fn request_at(
    socket: &Path,
    call: &DaemonCall,
    timeout: Duration,
) -> Result<DaemonReply, String> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let mut stream = UnixStream::connect(socket)
        .await
        .map_err(|err| format!("daemon connect {}: {err}", socket.display()))?;
    if !peer_is_owner(&stream) {
        return Err("daemon: socket owned by another user".to_string());
    }
    let mut request = serde_json::to_vec(call).map_err(|err| format!("daemon encode: {err}"))?;
    request.push(b'\n');
    stream
        .write_all(&request)
        .await
        .map_err(|err| format!("daemon write: {err}"))?;
    let mut reader = BufReader::new(stream).take((MAX_LINE_BYTES + 1) as u64);
    let mut line = Vec::new();
    let read = tokio::time::timeout(timeout, reader.read_until(b'\n', &mut line))
        .await
        .map_err(|_| "daemon: reply timed out".to_string())?
        .map_err(|err| format!("daemon read: {err}"))?;
    if line.len() > MAX_LINE_BYTES {
        return Err("daemon: reply too large".into());
    }
    if read == 0 {
        return Err("daemon: empty reply".to_string());
    }
    serde_json::from_slice(&line).map_err(|err| format!("daemon: bad reply: {err}"))
}

/// Verifies the peer of `stream` runs as the same user.
#[cfg(target_os = "linux")]
fn peer_is_owner(stream: &tokio::net::UnixStream) -> bool {
    use std::os::fd::AsRawFd;

    #[repr(C)]
    struct Ucred {
        pid: libc::pid_t,
        uid: libc::uid_t,
        gid: libc::gid_t,
    }
    let mut cred = Ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<Ucred>() as libc::socklen_t;
    // SAFETY: the fd is a connected Unix socket and the buffer matches SO_PEERCRED.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut len,
        )
    };
    rc == 0 && cred.uid == current_uid()
}

#[cfg(target_os = "linux")]
fn set_socket_mode(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|err| format!("daemon socket mode: {err}"))
}

/// Takes the exclusive lock that guarantees a single daemon per socket.
#[cfg(target_os = "linux")]
fn take_lock(socket: &Path) -> Option<std::os::fd::OwnedFd> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let owned = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(lock_path(socket))
        .ok()?;
    let meta = owned.metadata().ok()?;
    if !meta.is_file() || meta.uid() != current_uid() {
        return None;
    }
    // SAFETY: `owned` holds a valid descriptor for the lock file.
    let locked = unsafe { libc::flock(owned.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
    locked.then(|| owned.into())
}

/// Recovers the lock descriptor inherited from the process that spawned us.
#[cfg(target_os = "linux")]
fn adopt_lock(socket: &Path) -> Result<std::os::fd::OwnedFd, String> {
    use std::os::fd::{FromRawFd, OwnedFd};

    if let Some(fd) = std::env::var_os(LOCK_FD_ENV)
        .and_then(|value| value.to_str().and_then(|value| value.parse::<i32>().ok()))
    {
        use std::os::unix::fs::MetadataExt;
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: fstat initializes the output on success.
        if fd >= 3 && unsafe { libc::fstat(fd, stat.as_mut_ptr()) } == 0 {
            // SAFETY: fstat succeeded.
            let stat = unsafe { stat.assume_init() };
            let matches = lock_path(socket).symlink_metadata().is_ok_and(|meta| {
                meta.is_file()
                    && meta.uid() == current_uid()
                    && meta.dev() == stat.st_dev
                    && meta.ino() == stat.st_ino
            });
            // SAFETY: both operations use the checked inherited descriptor.
            if matches
                && unsafe {
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) == 0
                        && libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) == 0
                }
            {
                // SAFETY: the launcher transferred this lock descriptor to the worker.
                return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
            }
        }
    }
    take_lock(socket).ok_or_else(|| "daemon already running".to_string())
}

#[cfg(target_os = "linux")]
fn lock_path(socket: &Path) -> PathBuf {
    let mut path = socket.as_os_str().to_owned();
    path.push(".lock");
    PathBuf::from(path)
}

/// Spawns a detached worker and waits until it answers.
#[cfg(target_os = "linux")]
async fn start_worker(socket: &Path) -> bool {
    use std::os::fd::AsRawFd;

    let Some(lock) = take_lock(socket) else {
        // Another process is starting the daemon; give it time to bind.
        return wait_for_socket(socket).await;
    };
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let fd = lock.as_raw_fd();
    // SAFETY: clearing FD_CLOEXEC lets the child inherit the held lock.
    unsafe { libc::fcntl(fd, libc::F_SETFD, 0) };

    let mut command = std::process::Command::new(exe);
    command
        .arg(WORKER_ARG)
        .arg(socket)
        .env(LOCK_FD_ENV, fd.to_string())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // SAFETY: `setsid` and `chdir` are async-signal-safe and touch nothing shared.
    unsafe {
        use std::os::unix::process::CommandExt;
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let spawned = command.spawn().is_ok();
    // SAFETY: restore CLOEXEC so later children of this process inherit nothing.
    unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    drop(lock);
    if !spawned {
        return false;
    }
    wait_for_socket(socket).await
}

#[cfg(target_os = "linux")]
async fn wait_for_socket(socket: &Path) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if tokio::net::UnixStream::connect(socket).await.is_ok() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

/// Returns the process-tree proportional set size in bytes.
///
/// Reads `smaps_rollup` where available, since it already sums shared pages
/// correctly; `statm` is the fallback on older kernels.
#[cfg(target_os = "linux")]
pub fn tree_pss(root: u32) -> u64 {
    let mut total = 0u64;
    let mut queue = vec![(root, 0u8)];
    while let Some((pid, depth)) = queue.pop() {
        total = total.saturating_add(process_pss(pid));
        if depth >= 3 {
            continue;
        }
        queue.extend(child_pids(pid).into_iter().map(|pid| (pid, depth + 1)));
    }
    total
}

#[cfg(target_os = "linux")]
fn process_pss(pid: u32) -> u64 {
    let rollup = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup"));
    if let Some(kib) = rollup.ok().and_then(|text| {
        text.lines()
            .find_map(|line| line.strip_prefix("Pss:"))
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|kib| kib.parse::<u64>().ok())
    }) {
        return kib * 1024;
    }
    let statm = std::fs::read_to_string(format!("/proc/{pid}/statm"));
    if let Some(pages) = statm.ok().and_then(|text| {
        text.split_whitespace()
            .nth(1)
            .and_then(|pages| pages.parse::<u64>().ok())
    }) {
        return pages.saturating_mul(page_size());
    }
    0
}

#[cfg(target_os = "linux")]
fn page_size() -> u64 {
    // SAFETY: `sysconf` is read-only and always succeeds for `_SC_PAGESIZE`.
    unsafe { libc::sysconf(libc::_SC_PAGESIZE) as u64 }
}

#[cfg(target_os = "linux")]
fn child_pids(parent: u32) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        // The command name can contain spaces; the fields after the last ')' are stable.
        let Some((_, tail)) = stat.rsplit_once(')') else {
            continue;
        };
        let ppid = tail
            .split_whitespace()
            .nth(1)
            .and_then(|value| value.parse::<u32>().ok());
        if ppid == Some(parent) {
            out.push(pid);
        }
    }
    out
}

/// Returns the argument that marks a worker process, for the app to route.
pub fn worker_arg() -> &'static str {
    WORKER_ARG
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_path_lands_in_a_private_place() {
        let path = default_socket_path();
        assert!(path.to_string_lossy().ends_with(SOCKET_NAME));
        assert!(path.is_absolute());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn daemon_lock_refuses_symlinks() {
        let mut nonce = [0u8; 8];
        getrandom::fill(&mut nonce).unwrap();
        let socket = std::env::temp_dir().join(format!("rc-lock-{}", u64::from_ne_bytes(nonce)));
        let path = lock_path(&socket);
        std::os::unix::fs::symlink(&socket, &path).unwrap();
        assert!(take_lock(&socket).is_none());
        assert!(!socket.exists());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn protocol_round_trips_over_json_lines() {
        let status = DaemonStatus {
            pid: 42,
            uptime_ms: 1000,
            fetching: 1,
            served: 7,
            recycled: 2,
            pss_bytes: 1024 * 1024,
        };
        let cases = [
            DaemonCall::Status,
            DaemonCall::Stop,
            DaemonCall::Fetch(Box::new(CdpFetchOpts::new(
                "https://example.test/",
                crate::cdp::BrowserScreen::Headless,
            ))),
        ];
        for call in cases {
            let encoded = serde_json::to_string(&call).expect("encode call");
            assert_eq!(
                serde_json::from_str::<DaemonCall>(&encoded).expect("decode call"),
                call
            );
        }
        let replies = [
            DaemonReply::Status(status.clone()),
            DaemonReply::Stopped,
            DaemonReply::FetchOk(Box::default()),
            DaemonReply::FetchErr {
                message: "boom".into(),
            },
        ];
        for reply in replies {
            let encoded = serde_json::to_string(&reply).expect("encode reply");
            assert_eq!(
                serde_json::from_str::<DaemonReply>(&encoded).expect("decode reply"),
                reply
            );
        }
        assert_eq!(status.pss_mib(), 1.0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn own_process_has_a_measurable_pss() {
        let pss = tree_pss(std::process::id());
        assert!(pss > 0, "pss was {pss}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn child_scan_finds_no_children_of_init_style_pid() {
        assert!(child_pids(u32::MAX).is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn status_is_none_without_a_daemon() {
        let dir = std::env::temp_dir().join(format!("rc-daemon-none-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let socket = dir.join("absent.sock");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let status = runtime.block_on(async {
            request_at(&socket, &DaemonCall::Status, Duration::from_millis(200)).await
        });
        assert!(status.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn worker_answers_status_and_stops() {
        let dir = std::env::temp_dir().join(format!("rc-daemon-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let socket = dir.join("d.sock");
        let worker_socket = socket.clone();
        let worker = tokio::spawn(async move { run_daemon_worker(worker_socket).await });

        let mut ready = false;
        for _ in 0..100 {
            if tokio::net::UnixStream::connect(&socket).await.is_ok() {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(ready, "worker never bound its socket");

        let status = request_at(&socket, &DaemonCall::Status, Duration::from_secs(2))
            .await
            .expect("status");
        match status {
            DaemonReply::Status(status) => {
                assert_eq!(status.pid, std::process::id() as i32);
                assert_eq!(status.fetching, 0);
                assert_eq!(status.served, 0);
                assert_eq!(status.recycled, 0);
            }
            other => panic!("unexpected reply {other:?}"),
        }

        let stopped = request_at(&socket, &DaemonCall::Stop, Duration::from_secs(2))
            .await
            .expect("stop");
        assert_eq!(stopped, DaemonReply::Stopped);
        let result = tokio::time::timeout(Duration::from_secs(5), worker)
            .await
            .expect("worker exited")
            .expect("worker task");
        assert!(result.is_ok(), "{result:?}");
        assert!(!socket.exists(), "worker must remove its socket");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_second_worker_is_refused_while_one_runs() {
        let dir = std::env::temp_dir().join(format!("rc-daemon-race-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let socket = dir.join("r.sock");
        let first_socket = socket.clone();
        let first = tokio::spawn(async move { run_daemon_worker(first_socket).await });

        let mut ready = false;
        for _ in 0..100 {
            if tokio::net::UnixStream::connect(&socket).await.is_ok() {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(ready);

        // A second worker must refuse to bind rather than steal the socket.
        let second = run_daemon_worker(socket.clone()).await;
        assert!(second.is_err(), "second worker should be refused");

        let _ = request_at(&socket, &DaemonCall::Stop, Duration::from_secs(2)).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), first).await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
