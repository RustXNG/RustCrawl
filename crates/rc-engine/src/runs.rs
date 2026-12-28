//! Byte-bounded async run store with live SSE broadcast and SSRF-safe HMAC webhooks.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::broadcast;

use crate::net::validate_public_url;

const MAX_RUNS: usize = 256;
const MAX_ACTIVE_RUNS: usize = 32;
const MAX_RUN_BYTES: usize = 16 * 1024 * 1024;
const MAX_STORE_BYTES: usize = 128 * 1024 * 1024;
const MAX_RUN_ERRORS: usize = 512;
const MAX_WEBHOOK_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunKind {
    Crawl,
    Batch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Running,
    Done,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookTarget {
    pub url: String,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum RunEvent {
    Item { item: Value },
    Error { error: Value },
    Finished { state: RunState, total: usize },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunSnapshot {
    pub id: String,
    pub kind: RunKind,
    pub state: RunState,
    pub count: usize,
    pub total: usize,
    pub items: Vec<Value>,
    pub errors: Vec<Value>,
    pub truncated: bool,
    pub created_at: String,
}

// Shared so persist snapshots copy pointers instead of payloads.
type Values = Arc<Vec<Arc<Value>>>;

#[derive(Serialize)]
struct PersistSnapshot {
    id: String,
    kind: RunKind,
    state: RunState,
    count: usize,
    total: usize,
    items: Values,
    errors: Values,
    truncated: bool,
    created_at: String,
}

struct Entry {
    id: String,
    kind: RunKind,
    state: RunState,
    total: usize,
    items: Values,
    errors: Values,
    bytes: usize,
    truncated: bool,
    created_at: String,
    cancel: Arc<AtomicBool>,
    events: broadcast::Sender<RunEvent>,
}

struct StoreInner {
    map: HashMap<String, Entry>,
    order: VecDeque<String>,
    total_bytes: usize,
}

impl StoreInner {
    fn evict_one_terminal(&mut self) -> bool {
        let Some(pos) = self.order.iter().position(|existing| {
            self.map
                .get(existing)
                .is_some_and(|e| e.state != RunState::Running)
        }) else {
            return false;
        };
        if let Some(evict) = self.order.remove(pos)
            && let Some(removed) = self.map.remove(&evict)
        {
            self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
            return true;
        }
        false
    }
}

#[derive(Clone)]
pub struct RunStore {
    inner: Arc<RwLock<StoreInner>>,
    persist_path: Option<PathBuf>,
    pending: Arc<AtomicUsize>,
}

impl Default for RunStore {
    fn default() -> Self {
        Self::new()
    }
}

impl RunStore {
    pub fn new() -> Self {
        Self::with_persist(None)
    }

    pub fn with_persist(persist_path: Option<PathBuf>) -> Self {
        let mut map = HashMap::new();
        let mut order = VecDeque::new();
        let mut total_bytes = 0usize;
        if let Some(p) = persist_path.as_deref()
            && let Ok(meta) = std::fs::metadata(p)
            && meta.is_file()
            && meta.len() <= (MAX_STORE_BYTES as u64) * 2
            && let Ok(bytes) = std::fs::read(p)
            && let Ok(snaps) = serde_json::from_slice::<Vec<RunSnapshot>>(&bytes)
        {
            for snap in snaps.into_iter().take(MAX_RUNS) {
                let sz = snap
                    .items
                    .iter()
                    .chain(&snap.errors)
                    .map(json_size)
                    .fold(0usize, usize::saturating_add);
                if sz > MAX_RUN_BYTES || map.contains_key(&snap.id) {
                    continue;
                }
                if total_bytes.saturating_add(sz) > MAX_STORE_BYTES {
                    break;
                }
                total_bytes += sz;
                let state = if snap.state == RunState::Running {
                    RunState::Failed
                } else {
                    snap.state
                };
                let (tx, _) = broadcast::channel(16);
                order.push_back(snap.id.clone());
                map.insert(
                    snap.id.clone(),
                    Entry {
                        id: snap.id,
                        kind: snap.kind,
                        state,
                        total: snap.total,
                        items: share(snap.items),
                        errors: share(snap.errors),
                        bytes: sz,
                        truncated: snap.truncated,
                        created_at: snap.created_at,
                        cancel: Arc::new(AtomicBool::new(true)),
                        events: tx,
                    },
                );
            }
        }
        Self {
            inner: Arc::new(RwLock::new(StoreInner {
                map,
                order,
                total_bytes,
            })),
            persist_path,
            pending: Arc::default(),
        }
    }

    fn persist_async(&self) {
        let Some(path) = self.persist_path.clone() else {
            return;
        };
        // Only the first requester starts a worker; changes during I/O trigger another pass.
        if self.pending.fetch_add(1, Ordering::AcqRel) != 0 {
            return;
        }
        let store = self.clone();
        let persist = move || loop {
            let batch = store.pending.load(Ordering::Acquire);
            store.persist_once(&path);
            if store.pending.fetch_sub(batch, Ordering::AcqRel) == batch {
                break;
            }
        };
        crate::persist::schedule(persist);
    }

    fn persist_once(&self, path: &Path) {
        let snaps: Vec<PersistSnapshot> = {
            // Never panic here: a dead worker would leave `pending` stuck.
            let s = self.inner.read().unwrap_or_else(|e| e.into_inner());
            s.order
                .iter()
                .filter_map(|id| s.map.get(id))
                .filter(|e| e.state != RunState::Running)
                .map(|e| PersistSnapshot {
                    id: e.id.clone(),
                    kind: e.kind,
                    state: e.state,
                    count: e.items.len(),
                    total: e.total,
                    items: Arc::clone(&e.items),
                    errors: Arc::clone(&e.errors),
                    truncated: e.truncated,
                    created_at: e.created_at.clone(),
                })
                .collect()
        };
        match serde_json::to_vec(&snaps) {
            Ok(data) => {
                if let Err(e) = save_runs_atomic(path, &data) {
                    tracing::warn!("run store persist failed: {e}");
                }
            }
            Err(e) => tracing::warn!("run store serialization failed: {e}"),
        }
    }

    /// Creates a new run, returning `None` if active or total capacity is exhausted.
    pub fn try_create(&self, kind: RunKind, total: usize) -> Option<(String, Arc<AtomicBool>)> {
        let mut s = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let active = s
            .map
            .values()
            .filter(|e| e.state == RunState::Running)
            .count();
        if active >= MAX_ACTIVE_RUNS {
            return None;
        }
        while s.map.len() >= MAX_RUNS && s.evict_one_terminal() {}
        if s.map.len() >= MAX_RUNS {
            return None;
        }
        let id = gen_id()?;
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, _) = broadcast::channel(256);
        let entry = Entry {
            id: id.clone(),
            kind,
            state: RunState::Running,
            total,
            items: Values::default(),
            errors: Values::default(),
            bytes: 0,
            truncated: false,
            created_at: Utc::now().to_rfc3339(),
            cancel: cancel.clone(),
            events: tx,
        };
        s.order.push_back(id.clone());
        s.map.insert(id.clone(), entry);
        Some((id, cancel))
    }

    pub fn subscribe(&self, id: &str) -> Option<(broadcast::Receiver<RunEvent>, Option<RunState>)> {
        let s = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let e = s.map.get(id)?;
        let terminal = (e.state != RunState::Running).then_some(e.state);
        Some((e.events.subscribe(), terminal))
    }

    pub fn push_item(&self, id: &str, item: Value) {
        self.push(id, item, false);
    }

    pub fn push_error(&self, id: &str, error: Value) {
        self.push(id, error, true);
    }

    fn push(&self, id: &str, value: Value, is_error: bool) {
        let size = json_size(&value);
        // Declared before the lock so an unused clone is also dropped outside it.
        let mut live = self.has_subscribers(id).then(|| value.clone());
        let value = Arc::new(value);
        let mut s = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let Some(e) = s.map.get_mut(id) else { return };
        if e.state != RunState::Running {
            return;
        }
        if e.bytes.saturating_add(size) > MAX_RUN_BYTES
            || (is_error && e.errors.len() >= MAX_RUN_ERRORS)
        {
            e.truncated = true;
            return;
        }
        while s.total_bytes.saturating_add(size) > MAX_STORE_BYTES && s.evict_one_terminal() {}
        let over = s.total_bytes.saturating_add(size) > MAX_STORE_BYTES;
        let e = s
            .map
            .get_mut(id)
            .expect("running entries cannot be evicted");
        if over {
            e.truncated = true;
            return;
        }
        if e.events.receiver_count() > 0 {
            // Falls back only if a subscriber joined after the check above.
            let payload = live.take().unwrap_or_else(|| Value::clone(&value));
            let _ = e.events.send(if is_error {
                RunEvent::Error { error: payload }
            } else {
                RunEvent::Item { item: payload }
            });
        }
        if is_error {
            Arc::make_mut(&mut e.errors).push(value);
        } else {
            Arc::make_mut(&mut e.items).push(value);
            e.total = e.total.max(e.items.len());
        }
        e.bytes += size;
        s.total_bytes += size;
    }

    fn has_subscribers(&self, id: &str) -> bool {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .map
            .get(id)
            .is_some_and(|e| e.events.receiver_count() > 0)
    }

    /// Returns a run's total without cloning its items or errors.
    pub fn run_total(&self, id: &str) -> Option<usize> {
        let s = self.inner.read().unwrap_or_else(|e| e.into_inner());
        s.map.get(id).map(|e| e.total)
    }

    pub fn finish(&self, id: &str, state: RunState, total: usize) -> RunState {
        self.transition(id, state, Some(total), false)
            .unwrap_or(state)
    }

    fn transition(
        &self,
        id: &str,
        state: RunState,
        total: Option<usize>,
        truncated: bool,
    ) -> Option<RunState> {
        {
            let mut s = self.inner.write().unwrap_or_else(|e| e.into_inner());
            let e = s.map.get_mut(id)?;
            if e.state != RunState::Running || state == RunState::Running {
                return Some(e.state);
            }
            if state == RunState::Cancelled {
                e.cancel.store(true, Ordering::Relaxed);
            }
            e.state = state;
            e.truncated |= truncated;
            e.total = total.unwrap_or(e.total).max(e.items.len());
            let _ = e.events.send(RunEvent::Finished {
                state,
                total: e.total,
            });
        }
        if !self.inner.is_poisoned() {
            self.persist_async();
        }
        Some(state)
    }

    fn abandon(&self, id: &str) {
        self.transition(id, RunState::Failed, None, false);
    }

    pub fn cancel_state(&self, id: &str) -> Option<RunState> {
        self.transition(id, RunState::Cancelled, None, false)
    }

    pub fn cancel(&self, id: &str) -> bool {
        self.cancel_state(id) == Some(RunState::Cancelled)
    }

    pub fn get_page(&self, id: &str, offset: usize, limit: usize) -> Option<RunSnapshot> {
        let s = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let e = s.map.get(id)?;
        let start = offset.min(e.items.len());
        let end = start.saturating_add(limit).min(e.items.len());
        let items: Vec<Arc<Value>> = e.items[start..end].to_vec();
        let errors = Arc::clone(&e.errors);
        let mut page = RunSnapshot {
            id: e.id.clone(),
            kind: e.kind,
            state: e.state,
            count: e.items.len(),
            total: e.total,
            items: Vec::new(),
            errors: Vec::new(),
            truncated: e.truncated,
            created_at: e.created_at.clone(),
        };
        // Deep-clone payloads only after releasing the lock.
        drop(s);
        page.items = items.iter().map(|v| Value::clone(v)).collect();
        page.errors = errors.iter().map(|v| Value::clone(v)).collect();
        Some(page)
    }

    pub fn list(&self) -> Vec<Value> {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .map
            .values()
            .map(|e| {
                serde_json::json!({
                    "id": e.id,
                    "kind": e.kind,
                    "state": e.state,
                    "count": e.items.len(),
                    "total": e.total,
                    "bytes": e.bytes,
                    "truncated": e.truncated,
                    "created_at": e.created_at,
                })
            })
            .collect()
    }

    pub fn active(&self) -> usize {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .map
            .values()
            .filter(|e| e.state == RunState::Running)
            .count()
    }
}

/// Fails a run whose worker panics or is dropped before finishing it.
pub struct RunFinishGuard {
    store: RunStore,
    id: String,
    armed: bool,
}

impl RunFinishGuard {
    pub fn new(store: RunStore, id: String) -> Self {
        Self {
            store,
            id,
            armed: true,
        }
    }

    pub fn finish_crawl(mut self, state: RunState, total: usize, truncated: bool) -> RunState {
        self.armed = false;
        self.store
            .transition(&self.id, state, Some(total), truncated)
            .unwrap_or(state)
    }

    pub fn finish(mut self, state: RunState, total: usize) -> RunState {
        self.armed = false;
        self.store.finish(&self.id, state, total)
    }
}

impl Drop for RunFinishGuard {
    fn drop(&mut self) {
        if self.armed {
            self.store.abandon(&self.id);
        }
    }
}

fn share(values: Vec<Value>) -> Values {
    Arc::new(values.into_iter().map(Arc::new).collect())
}

// Counts serialized bytes without allocating the encoding.
fn json_size<T: Serialize + ?Sized>(value: &T) -> usize {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 += buf.len();
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, value).map_or(0, |()| counter.0)
}

fn save_runs_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut nonce = [0u8; 6];
    getrandom::fill(&mut nonce).map_err(|e| std::io::Error::other(e.to_string()))?;
    let suffix: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("runs.json");
    let tmp = path.with_file_name(format!(".{file_name}.{suffix}.tmp"));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    let result = f.write_all(data).and_then(|_| f.sync_all());
    drop(f);
    if let Err(e) = result.and_then(|_| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

fn gen_id() -> Option<String> {
    let mut b = [0u8; 8];
    getrandom::fill(&mut b).ok()?;
    let mut s = String::with_capacity(18);
    s.push_str("r_");
    for x in b {
        use std::fmt::Write;
        let _ = write!(&mut s, "{x:02x}");
    }
    Some(s)
}

pub fn hmac_sha256_hex(secret: &[u8], msg: &[u8]) -> String {
    const BLK: usize = 64;
    let mut key = [0u8; BLK];
    if secret.len() > BLK {
        let h = Sha256::digest(secret);
        key[..32].copy_from_slice(&h);
    } else {
        key[..secret.len()].copy_from_slice(secret);
    }
    let mut ipad = [0x36u8; BLK];
    let mut opad = [0x5cu8; BLK];
    for i in 0..BLK {
        ipad[i] ^= key[i];
        opad[i] ^= key[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let id = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(id);
    let mac = outer.finalize();
    let mut out = String::with_capacity(64);
    for x in mac {
        use std::fmt::Write;
        let _ = write!(&mut out, "{x:02x}");
    }
    out
}

pub async fn fire_webhook(
    client: &reqwest::Client,
    target: &WebhookTarget,
    event: &str,
    data: &Value,
) {
    let Ok(url) = validate_public_url(&target.url) else {
        tracing::warn!("blocked webhook to non-public target");
        return;
    };
    let mut payload = serde_json::json!({
        "event": event,
        "timestamp": Utc::now().to_rfc3339(),
        "data": data,
    });
    let mut body = match serde_json::to_vec(&payload) {
        Ok(b) => b,
        Err(_) => return,
    };
    if body.len() > MAX_WEBHOOK_BYTES {
        payload = serde_json::json!({
            "event": event,
            "timestamp": Utc::now().to_rfc3339(),
            "truncated": true,
            "data": { "id": data.get("id"), "state": data.get("state"), "count": data.get("count"), "total": data.get("total") },
        });
        body = match serde_json::to_vec(&payload) {
            Ok(b) => b,
            Err(_) => return,
        };
    }
    let mut req = client
        .post(url)
        .timeout(Duration::from_secs(8))
        .header("content-type", "application/json")
        .body(body.clone());
    if let Some(secret) = &target.secret {
        let sig = hmac_sha256_hex(secret.as_bytes(), &body);
        req = req.header("x-rustcrawl-sig", format!("sha256={sig}"));
    }
    for (k, v) in target.headers.iter().take(16) {
        let lower = k.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "host"
                | "connection"
                | "content-length"
                | "transfer-encoding"
                | "te"
                | "upgrade"
                | "expect"
                | "keep-alive"
                | "proxy-authorization"
                | "proxy-connection"
                | "x-rustcrawl-sig"
        ) {
            continue;
        }
        req = req.header(k.as_str(), v.as_str());
    }
    let _ = req.send().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_runs_are_immutable() {
        let store = RunStore::new();
        let (id, _) = store.try_create(RunKind::Batch, 1).unwrap();
        let (mut rx, _) = store.subscribe(&id).unwrap();
        assert!(store.cancel(&id));
        store.push_item(&id, Value::Null);
        store.push_error(&id, Value::Null);
        store.finish(&id, RunState::Done, 2);
        let snap = store.get_page(&id, 0, 10).unwrap();
        assert_eq!(snap.state, RunState::Cancelled);
        assert_eq!((snap.count, snap.errors.len(), snap.total), (0, 0, 1));
        assert!(matches!(
            rx.try_recv(),
            Ok(RunEvent::Finished {
                state: RunState::Cancelled,
                ..
            })
        ));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn concurrent_completions_restore_items_errors_and_totals() {
        let path = std::env::temp_dir().join(gen_id().unwrap());
        let store = RunStore::with_persist(Some(path.clone()));
        let ids: Vec<_> = (0..16)
            .map(|_| store.try_create(RunKind::Crawl, 2).unwrap().0)
            .collect();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut workers = Vec::new();
        for id in ids.clone() {
            let s = store.clone();
            workers.push(rt.spawn_blocking(move || {
                s.push_item(&id, Value::Bool(true));
                s.push_error(&id, Value::Null);
                RunFinishGuard::new(s, id).finish_crawl(RunState::Done, 1, true);
            }));
        }
        for worker in workers {
            rt.block_on(worker).unwrap();
        }
        drop(rt);
        let restored = RunStore::with_persist(Some(path.clone()));
        for id in ids {
            assert!(restored.get_page(&id, 0, 10).unwrap().truncated);
            assert!(!restored.cancel(&id));
        }
        assert!(restored.list().iter().all(|e| e["bytes"] == 8));
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn guard_releases_slot_on_panic_and_abort() {
        let store = RunStore::new();
        for _ in 0..=MAX_ACTIVE_RUNS {
            let (id, _) = store.try_create(RunKind::Batch, 3).expect("slot leaked");
            let guard = RunFinishGuard::new(store.clone(), id.clone());
            let (mut rx, _) = store.subscribe(&id).unwrap();
            let task = tokio::spawn(async move {
                let _guard = guard;
                panic!("worker failed");
            });
            assert!(task.await.unwrap_err().is_panic());
            assert_eq!(store.active(), 0);
            assert_eq!(store.get_page(&id, 0, 0).unwrap().state, RunState::Failed);
            assert!(matches!(
                rx.try_recv(),
                Ok(RunEvent::Finished {
                    state: RunState::Failed,
                    total: 3
                })
            ));
        }

        // Dropped before its first poll.
        let (id, _) = store.try_create(RunKind::Crawl, 1).unwrap();
        let guard = RunFinishGuard::new(store.clone(), id.clone());
        let task = tokio::spawn(async move {
            let _guard = guard;
            std::future::pending::<()>().await;
        });
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(store.active(), 0);
    }

    #[tokio::test]
    async fn pushes_reach_subscribers_and_persisted_file() {
        let path = std::env::temp_dir().join(format!("rc-runs-{}.json", gen_id().unwrap()));
        let store = RunStore::with_persist(Some(path.clone()));
        let (id, _) = store.try_create(RunKind::Batch, 0).unwrap();
        store.push_item(&id, Value::from("before"));
        let (mut rx, _) = store.subscribe(&id).unwrap();
        store.push_item(&id, Value::from("after"));
        store.push_error(&id, Value::from("bad"));
        assert!(matches!(rx.try_recv(), Ok(RunEvent::Item { item }) if item == "after"));
        assert!(matches!(rx.try_recv(), Ok(RunEvent::Error { error }) if error == "bad"));
        assert_eq!(store.run_total(&id), Some(2));
        assert_eq!(store.run_total("missing"), None);
        let page = store.get_page(&id, 1, usize::MAX).unwrap();
        assert_eq!(page.items, ["after"]);
        store.finish(&id, RunState::Done, 2);
        tokio::time::timeout(Duration::from_secs(5), async {
            while store.pending.load(Ordering::Acquire) != 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let loaded = RunStore::with_persist(Some(path.clone()));
        let page = loaded.get_page(&id, 0, 10).unwrap();
        assert_eq!(page.items, ["before", "after"]);
        assert_eq!(page.errors, ["bad"]);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn poisoned_lock_still_serves_state() {
        let store = RunStore::default();
        let (id, _) = store.try_create(RunKind::Batch, 3).expect("slot");
        let poisoner = store.clone();
        let id_clone = id.clone();
        // Panic while holding the write guard so the mutex is poisoned.
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.inner.write().expect("lock");
            let _ = id_clone;
            panic!("poison the store");
        })
        .join();
        assert!(store.inner.is_poisoned());
        store.push_item(&id, Value::from("after-poison"));
        assert_eq!(store.get_page(&id, 0, 10).map(|page| page.count), Some(1));
        store.finish(&id, RunState::Done, 1);
        assert_eq!(
            store.get_page(&id, 0, 10).map(|page| page.state),
            Some(RunState::Done)
        );
    }

    #[test]
    fn oversized_run_file_is_ignored() {
        let path = std::env::temp_dir().join(gen_id().unwrap());
        let f = std::fs::File::create(&path).unwrap();
        f.set_len(MAX_STORE_BYTES as u64 * 2 + 1).unwrap();
        drop(f);
        assert!(RunStore::with_persist(Some(path.clone())).list().is_empty());
        std::fs::remove_file(path).unwrap();
    }
}
