//! Byte-bounded async run store with live SSE broadcast and SSRF-safe HMAC webhooks.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::broadcast;

use crate::net::validate_public_url;

const MAX_RUNS: usize = 256;
const MAX_RUN_BYTES: usize = 64 * 1024 * 1024;
const MAX_RUN_ERRORS: usize = 512;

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

struct Entry {
    id: String,
    kind: RunKind,
    state: RunState,
    total: usize,
    items: Vec<Value>,
    errors: Vec<Value>,
    bytes: usize,
    truncated: bool,
    created_at: String,
    cancel: Arc<AtomicBool>,
    events: broadcast::Sender<RunEvent>,
}

#[derive(Clone, Default)]
pub struct RunStore {
    inner: Arc<RwLock<HashMap<String, Entry>>>,
    order: Arc<RwLock<VecDeque<String>>>,
}

impl RunStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn create(&self, kind: RunKind, total: usize) -> (String, Arc<AtomicBool>) {
        let id = gen_id();
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, _) = broadcast::channel(128);
        let entry = Entry {
            id: id.clone(),
            kind,
            state: RunState::Running,
            total,
            items: Vec::new(),
            errors: Vec::new(),
            bytes: 0,
            truncated: false,
            created_at: Utc::now().to_rfc3339(),
            cancel: cancel.clone(),
            events: tx,
        };
        let mut map = self.inner.write().expect("run store poisoned");
        let mut order = self.order.write().expect("run order poisoned");
        if map.len() >= MAX_RUNS
            && let Some(pos) = order.iter().position(|existing| {
                map.get(existing)
                    .is_some_and(|e| e.state != RunState::Running)
            })
            && let Some(evict) = order.remove(pos)
        {
            map.remove(&evict);
        }
        order.push_back(id.clone());
        map.insert(id.clone(), entry);
        (id, cancel)
    }

    pub fn subscribe(&self, id: &str) -> Option<broadcast::Receiver<RunEvent>> {
        self.inner
            .read()
            .expect("run store poisoned")
            .get(id)
            .map(|e| e.events.subscribe())
    }

    pub fn push_item(&self, id: &str, item: Value) {
        if let Some(e) = self.inner.write().expect("run store poisoned").get_mut(id) {
            let size = serde_json::to_vec(&item).map_or(0, |v| v.len());
            if e.bytes.saturating_add(size) > MAX_RUN_BYTES {
                e.truncated = true;
                return;
            }
            e.bytes += size;
            let _ = e.events.send(RunEvent::Item { item: item.clone() });
            e.items.push(item);
            if e.total < e.items.len() {
                e.total = e.items.len();
            }
        }
    }

    pub fn push_error(&self, id: &str, error: Value) {
        if let Some(e) = self.inner.write().expect("run store poisoned").get_mut(id) {
            let _ = e.events.send(RunEvent::Error {
                error: error.clone(),
            });
            if e.errors.len() < MAX_RUN_ERRORS {
                e.errors.push(error);
            }
        }
    }

    pub fn finish(&self, id: &str, state: RunState, total: usize) {
        if let Some(e) = self.inner.write().expect("run store poisoned").get_mut(id) {
            e.state = state;
            e.total = total.max(e.items.len());
            let _ = e.events.send(RunEvent::Finished {
                state,
                total: e.total,
            });
        }
    }

    pub fn cancel(&self, id: &str) -> bool {
        if let Some(e) = self.inner.write().expect("run store poisoned").get_mut(id) {
            e.cancel.store(true, Ordering::Relaxed);
            if e.state == RunState::Running {
                e.state = RunState::Cancelled;
            }
            return true;
        }
        false
    }

    pub fn get_page(&self, id: &str, offset: usize, limit: usize) -> Option<RunSnapshot> {
        let map = self.inner.read().expect("run store poisoned");
        let e = map.get(id)?;
        let start = offset.min(e.items.len());
        let end = (start + limit).min(e.items.len());
        Some(RunSnapshot {
            id: e.id.clone(),
            kind: e.kind,
            state: e.state,
            count: e.items.len(),
            total: e.total,
            items: e.items[start..end].to_vec(),
            errors: e.errors.clone(),
            truncated: e.truncated,
            created_at: e.created_at.clone(),
        })
    }

    pub fn list(&self) -> Vec<Value> {
        self.inner
            .read()
            .expect("run store poisoned")
            .values()
            .map(|e| {
                serde_json::json!({
                    "id": e.id,
                    "kind": e.kind,
                    "state": e.state,
                    "count": e.items.len(),
                    "total": e.total,
                    "truncated": e.truncated,
                    "created_at": e.created_at,
                })
            })
            .collect()
    }

    pub fn active(&self) -> usize {
        self.inner
            .read()
            .expect("run store poisoned")
            .values()
            .filter(|e| e.state == RunState::Running)
            .count()
    }
}

fn gen_id() -> String {
    let mut b = [0u8; 8];
    getrandom::fill(&mut b).expect("OS RNG unavailable");
    let mut s = String::with_capacity(18);
    s.push_str("r_");
    for x in b {
        use std::fmt::Write;
        let _ = write!(&mut s, "{x:02x}");
    }
    s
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
    let payload = serde_json::json!({
        "event": event,
        "timestamp": Utc::now().to_rfc3339(),
        "data": data,
    });
    let Ok(body) = serde_json::to_vec(&payload) else {
        return;
    };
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
            "host" | "connection" | "content-length" | "transfer-encoding" | "x-rustcrawl-sig"
        ) {
            continue;
        }
        req = req.header(k.as_str(), v.as_str());
    }
    let _ = req.send().await;
}
