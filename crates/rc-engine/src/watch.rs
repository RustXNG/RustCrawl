//! Change monitoring with LCS line diff, keyed by `(url, only_main)` plus optional extraction/header scope,
//! and optional atomic JSON snapshot persistence (zero database required).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::doc::ExtractMode;
use crate::slice::utf8_prefix;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffStatus {
    FirstSeen,
    Unchanged,
    Changed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredSnapshot {
    url: String,
    only_main: bool,
    xxh64: String,
    sha256: String,
    simhash64: u64,
    #[serde(default)]
    etag: Option<String>,
    #[serde(default)]
    last_modified: Option<String>,
    recorded_at: String,
    text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffEntry {
    pub url: String,
    pub status: DiffStatus,
    pub previous_at: Option<String>,
    pub recorded_at: String,
    pub hamming_distance: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
}

const MAX_SNAP_TEXT_BYTES: usize = 64 * 1024;
const MAX_WATCH_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_WATCH_ENTRIES: usize = 1024;
const MAX_DIFF_LINES: usize = 120;
const MAX_LCS_LINES: usize = 256;

#[derive(Clone)]
pub struct WatchStore {
    inner: Arc<RwLock<BTreeMap<String, Arc<StoredSnapshot>>>>,
    path: Option<PathBuf>,
    pending: Arc<AtomicUsize>,
}

impl Default for WatchStore {
    fn default() -> Self {
        Self::new(None)
    }
}

/// Reads a persisted watch map, backing up a corrupt file instead of stalling.
fn load_watch_file(path: &Path, writable: &mut bool) -> BTreeMap<String, Arc<StoredSnapshot>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) => {
            *writable = false;
            tracing::warn!("watch file read failed: {err}");
            return BTreeMap::new();
        }
    };
    match serde_json::from_slice::<BTreeMap<String, Arc<StoredSnapshot>>>(&bytes) {
        Ok(map) => map,
        Err(err) => {
            let mut backup = path.as_os_str().to_owned();
            backup.push(format!(
                ".corrupt-{}",
                Utc::now().timestamp_nanos_opt().unwrap_or_default()
            ));
            tracing::warn!("watch file parse failed: {err}");
            if let Err(rename_err) = std::fs::rename(path, backup) {
                *writable = false;
                tracing::warn!("watch backup failed, disabling persistence: {rename_err}");
            }
            BTreeMap::new()
        }
    }
}

/// Keeps the newest [`MAX_WATCH_ENTRIES`] entries so memory stays bounded.
fn cap_loaded_entries(
    mut map: BTreeMap<String, Arc<StoredSnapshot>>,
) -> BTreeMap<String, Arc<StoredSnapshot>> {
    if map.len() <= MAX_WATCH_ENTRIES {
        return map;
    }
    let mut by_age: Vec<(String, String)> = map
        .iter()
        .map(|(key, snap)| (key.clone(), snap.recorded_at.clone()))
        .collect();
    by_age.sort_by(|left, right| right.1.cmp(&left.1));
    for (key, _) in by_age.into_iter().skip(MAX_WATCH_ENTRIES) {
        map.remove(&key);
    }
    map
}

impl WatchStore {
    pub fn new(persist_path: Option<PathBuf>) -> Self {
        let mut writable = true;
        let initial = match persist_path.as_deref() {
            Some(p) if p.exists() => {
                // Refuse an oversized file before reading it into memory.
                if std::fs::metadata(p).is_ok_and(|meta| meta.len() > MAX_WATCH_FILE_BYTES) {
                    writable = false;
                    tracing::warn!(
                        "watch file {} exceeds {MAX_WATCH_FILE_BYTES} bytes; ignoring",
                        p.display()
                    );
                    BTreeMap::new()
                } else {
                    load_watch_file(p, &mut writable)
                }
            }
            _ => BTreeMap::new(),
        };
        Self {
            inner: Arc::new(RwLock::new(cap_loaded_entries(initial))),
            path: persist_path.filter(|_| writable),
            pending: Arc::default(),
        }
    }

    pub fn count(&self) -> usize {
        self.inner.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn list(&self) -> Vec<String> {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|s| s.url.clone())
            .collect()
    }

    /// Returns stored `(etag, last_modified)` validators for conditional revalidation.
    pub fn validators(&self, url: &str, only_main: bool) -> (Option<String>, Option<String>) {
        self.validators_scoped(url, only_main, "")
    }

    /// Returns stored `(etag, last_modified)` validators for a scoped watch variant.
    pub fn validators_scoped(
        &self,
        url: &str,
        only_main: bool,
        scope: &str,
    ) -> (Option<String>, Option<String>) {
        let key = watch_key(url, only_main, scope);
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .map(|s| (s.etag.clone(), s.last_modified.clone()))
            .unwrap_or((None, None))
    }

    /// Compares `content` against the prior snapshot for `(url, only_main)` and updates it.
    pub fn record(
        &self,
        url: &str,
        only_main: bool,
        xxh64: &str,
        sha256: &str,
        content: &str,
    ) -> DiffEntry {
        self.record_with_validators(url, only_main, xxh64, sha256, content, None, None)
    }

    /// Records a snapshot while storing optional HTTP `ETag` / `Last-Modified` validators.
    #[allow(clippy::too_many_arguments)]
    pub fn record_with_validators(
        &self,
        url: &str,
        only_main: bool,
        xxh64: &str,
        sha256: &str,
        content: &str,
        etag: Option<String>,
        last_modified: Option<String>,
    ) -> DiffEntry {
        self.record_scoped(
            url,
            only_main,
            "",
            xxh64,
            sha256,
            content,
            etag,
            last_modified,
        )
    }

    /// Records a snapshot for a distinct extraction/header scope while keeping default keys compatible.
    #[allow(clippy::too_many_arguments)]
    pub fn record_scoped(
        &self,
        url: &str,
        only_main: bool,
        scope: &str,
        xxh64: &str,
        sha256: &str,
        content: &str,
        etag: Option<String>,
        last_modified: Option<String>,
    ) -> DiffEntry {
        let key = watch_key(url, only_main, scope);
        let simhash = rc_native::simhash64(content.as_bytes());
        let now = Utc::now().to_rfc3339();
        let preview = utf8_prefix(content, MAX_SNAP_TEXT_BYTES).to_string();
        let truncated_tail = content.len() > MAX_SNAP_TEXT_BYTES;

        let compare = |prev: Option<&Arc<StoredSnapshot>>| match prev {
            None => DiffEntry {
                url: url.to_string(),
                status: DiffStatus::FirstSeen,
                previous_at: None,
                recorded_at: now.clone(),
                hamming_distance: None,
                diff: None,
            },
            Some(prev) => {
                let same = prev.sha256 == sha256 && prev.xxh64 == xxh64;
                let diff = (!same).then(|| {
                    let raw_diff = lcs_unified_diff(&prev.text, &preview);
                    if raw_diff.is_empty() && truncated_tail {
                        "(change occurred beyond 64 KiB diff preview window)".to_string()
                    } else {
                        raw_diff
                    }
                });
                DiffEntry {
                    url: url.to_string(),
                    status: if same {
                        DiffStatus::Unchanged
                    } else {
                        DiffStatus::Changed
                    },
                    previous_at: Some(prev.recorded_at.clone()),
                    recorded_at: now.clone(),
                    hamming_distance: Some(rc_native::hamming64(prev.simhash64, simhash)),
                    diff,
                }
            }
        };

        // Diff outside the lock; redo it only if the snapshot changed meanwhile.
        let prev = self
            .inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .cloned();
        let mut entry = compare(prev.as_ref());

        let mut map = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let current = map.get(&key);
        if current.map(Arc::as_ptr) != prev.as_ref().map(Arc::as_ptr) {
            entry = compare(current);
        }

        if !map.contains_key(&key)
            && map.len() >= MAX_WATCH_ENTRIES
            && let Some(oldest) = map
                .iter()
                .min_by(|a, b| a.1.recorded_at.cmp(&b.1.recorded_at))
                .map(|(k, _)| k.clone())
        {
            map.remove(&oldest);
        }
        map.insert(
            key,
            Arc::new(StoredSnapshot {
                url: url.to_string(),
                only_main,
                xxh64: xxh64.to_string(),
                sha256: sha256.to_string(),
                simhash64: simhash,
                etag,
                last_modified,
                recorded_at: now.clone(),
                text: preview,
            }),
        );
        drop(map);
        if let Some(path) = self.path.clone()
            && self.pending.fetch_add(1, Ordering::AcqRel) == 0
        {
            let store = self.clone();
            let persist = move || loop {
                // Only the first writer starts a worker. Changes during I/O trigger another pass.
                let batch = store.pending.load(Ordering::Acquire);
                let snapshot = store
                    .inner
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                match serialize_watch(&snapshot, MAX_WATCH_FILE_BYTES as usize) {
                    Ok(data) => {
                        if let Err(e) = save_atomic_bytes(&path, &data) {
                            tracing::warn!("watch persist failed: {e}");
                        }
                    }
                    Err(e) => tracing::warn!("watch serialization failed: {e}"),
                }
                if store.pending.fetch_sub(batch, Ordering::AcqRel) == batch {
                    break;
                }
            };
            crate::persist::schedule(persist);
        }
        entry
    }
}

/// Computes a stable scope token for non-default watch extraction options.
pub fn watch_scope(
    mode: ExtractMode,
    headers: &HashMap<String, String>,
    include_tags: &[String],
    exclude_tags: &[String],
    watch_id: Option<&str>,
) -> String {
    let custom_id = watch_id.map(str::trim).filter(|s| !s.is_empty());
    if mode == ExtractMode::Markdown
        && headers.is_empty()
        && include_tags.is_empty()
        && exclude_tags.is_empty()
        && custom_id.is_none()
    {
        return String::new();
    }
    let mut h = Sha256::new();
    let mode_tag = match mode {
        ExtractMode::Markdown => "markdown",
        ExtractMode::Text => "text",
        ExtractMode::Full => "full",
    };
    h.update(b"m:");
    h.update(mode_tag.as_bytes());
    h.update(b"\0id:");
    if let Some(id) = custom_id {
        h.update(id.as_bytes());
    }
    h.update(b"\0h:");
    let mut hdrs: Vec<(String, &str)> = headers
        .iter()
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim()))
        .collect();
    hdrs.sort();
    for (k, v) in hdrs {
        h.update(k.as_bytes());
        h.update(b"=");
        h.update(v.as_bytes());
        h.update(b"\0");
    }
    h.update(b"inc:");
    for t in include_tags {
        h.update(t.trim().as_bytes());
        h.update(b"\0");
    }
    h.update(b"exc:");
    for t in exclude_tags {
        h.update(t.trim().as_bytes());
        h.update(b"\0");
    }
    let sum = h.finalize();
    sum[..12].iter().map(|b| format!("{b:02x}")).collect()
}

// Lookups use the caller's URL, records the fetched one; both must agree.
fn watch_key(url: &str, only_main: bool, scope: &str) -> String {
    let parsed = url::Url::parse(url);
    let url = parsed.as_ref().map_or(url, url::Url::as_str);
    if scope.is_empty() {
        format!("{}|{url}", u8::from(only_main))
    } else {
        format!("{}|{scope}|{url}", u8::from(only_main))
    }
}

fn serialize_watch(
    snapshot: &BTreeMap<String, Arc<StoredSnapshot>>,
    limit: usize,
) -> serde_json::Result<Vec<u8>> {
    let mut entries: Vec<_> = snapshot.iter().collect();
    entries.sort_by(|a, b| b.1.recorded_at.cmp(&a.1.recorded_at));
    let mut data = vec![b'{'];
    for (key, value) in entries {
        let start = data.len();
        if start > 1 {
            data.push(b',');
        }
        serde_json::to_writer(&mut data, key)?;
        data.push(b':');
        serde_json::to_writer(&mut data, value)?;
        if data.len() >= limit {
            data.truncate(start);
            break;
        }
    }
    data.push(b'}');
    Ok(data)
}

fn save_atomic_bytes(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut nonce = [0u8; 6];
    getrandom::fill(&mut nonce).map_err(|e| std::io::Error::other(e.to_string()))?;
    let suffix: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("watches.json");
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

/// Computes a compact unified diff using LCS over trimmed-window lines.
fn lcs_unified_diff(old: &str, new: &str) -> String {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();

    // Trim shared prefix and suffix first to keep the DP matrix tiny.
    let mut prefix = 0usize;
    while prefix < a.len() && prefix < b.len() && a[prefix] == b[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < a.len() - prefix
        && suffix < b.len() - prefix
        && a[a.len() - 1 - suffix] == b[b.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let mid_a = &a[prefix..a.len() - suffix];
    let mid_b = &b[prefix..b.len() - suffix];
    if mid_a.is_empty() && mid_b.is_empty() {
        return String::new();
    }

    let n = mid_a.len().min(MAX_LCS_LINES);
    let m = mid_b.len().min(MAX_LCS_LINES);
    let cols = m + 1;
    let mut dp = vec![0u16; (n + 1) * cols];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i * cols + j] = if mid_a[i] == mid_b[j] {
                dp[(i + 1) * cols + (j + 1)] + 1
            } else {
                dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
            };
        }
    }

    let mut out = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while (i < n || j < m) && out.len() < MAX_DIFF_LINES {
        if i < n && j < m && mid_a[i] == mid_b[j] {
            i += 1;
            j += 1;
        } else if i < n && (j == m || dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)]) {
            out.push(format!("- {}", mid_a[i]));
            i += 1;
        } else {
            out.push(format!("+ {}", mid_b[j]));
            j += 1;
        }
    }
    if mid_a.len() > MAX_LCS_LINES || mid_b.len() > MAX_LCS_LINES || out.len() >= MAX_DIFF_LINES {
        out.push("... (diff truncated)".to_string());
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lcs_diff_handles_top_insertion_without_noise() {
        let store = WatchStore::new(None);
        let r1 = store.record("https://example.com", true, "h1", "s1", "a\nb\nc\nd");
        assert_eq!(r1.status, DiffStatus::FirstSeen);
        let r2 = store.record("https://example.com", true, "h2", "s2", "NEW\na\nb\nc\nd");
        assert_eq!(r2.status, DiffStatus::Changed);
        assert_eq!(r2.diff.as_deref(), Some("+ NEW"));
    }

    #[test]
    fn validators_match_unnormalized_urls() {
        let store = WatchStore::new(None);
        store.record_with_validators(
            "https://example.com/",
            true,
            "h",
            "s",
            "text",
            Some("\"v1\"".into()),
            Some("date".into()),
        );
        let want = (Some("\"v1\"".into()), Some("date".into()));
        assert_eq!(store.validators("https://example.com", true), want);
        assert_eq!(store.validators("HTTPS://EXAMPLE.com:443", true), want);
    }

    #[test]
    fn quarantines_corruption_and_persists_latest_snapshot() {
        let dir = std::env::temp_dir().join(format!(
            "rc-watch-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("store.json");
        std::fs::write(&path, b"{bad").unwrap();
        let store = WatchStore::new(Some(path.clone()));
        assert!(!path.exists());
        let backup = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap();
        assert!(
            backup
                .file_name()
                .to_str()
                .unwrap()
                .starts_with("store.json.corrupt-")
        );
        assert_eq!(std::fs::read(backup.path()).unwrap(), b"{bad");
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                for i in 0..100 {
                    store.record_with_validators(
                        "page",
                        true,
                        "h",
                        "s",
                        "text",
                        Some(i.to_string()),
                        None,
                    );
                }
            });
        let loaded = WatchStore::new(Some(path.clone()));
        assert_eq!(loaded.validators("page", true).0.as_deref(), Some("99"));
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(backup.path()).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn scoped_watch_keeps_modes_and_headers_independent() {
        let store = WatchStore::new(None);
        let default_scope = watch_scope(ExtractMode::Markdown, &HashMap::new(), &[], &[], None);
        assert!(default_scope.is_empty());

        let text_scope = watch_scope(ExtractMode::Text, &HashMap::new(), &[], &[], None);
        let en = HashMap::from([("X-Edition".into(), "English".into())]);
        let ja = HashMap::from([("x-edition".into(), "Japanese".into())]);
        let en_scope = watch_scope(ExtractMode::Markdown, &en, &[], &[], None);
        let ja_scope = watch_scope(ExtractMode::Markdown, &ja, &[], &[], None);

        let r1 = store.record_scoped(
            "https://example.com/",
            true,
            &default_scope,
            "h1",
            "s1",
            "# H",
            None,
            None,
        );
        let r2 = store.record_scoped(
            "https://example.com/",
            true,
            &text_scope,
            "h2",
            "s2",
            "H",
            None,
            None,
        );
        let r3 = store.record_scoped(
            "https://example.com/",
            true,
            &default_scope,
            "h1",
            "s1",
            "# H",
            None,
            None,
        );
        assert_eq!(
            (r1.status, r2.status, r3.status),
            (
                DiffStatus::FirstSeen,
                DiffStatus::FirstSeen,
                DiffStatus::Unchanged
            )
        );

        let e1 = store.record_scoped(
            "https://example.com/",
            true,
            &en_scope,
            "e1",
            "se1",
            "EN",
            None,
            None,
        );
        let j1 = store.record_scoped(
            "https://example.com/",
            true,
            &ja_scope,
            "j1",
            "sj1",
            "JA",
            None,
            None,
        );
        let e2 = store.record_scoped(
            "https://example.com/",
            true,
            &en_scope,
            "e1",
            "se1",
            "EN",
            None,
            None,
        );
        assert_eq!(
            (e1.status, j1.status, e2.status),
            (
                DiffStatus::FirstSeen,
                DiffStatus::FirstSeen,
                DiffStatus::Unchanged
            )
        );
    }

    fn snapshot(url: &str, recorded_at: &str) -> Arc<StoredSnapshot> {
        Arc::new(StoredSnapshot {
            url: url.to_string(),
            only_main: true,
            xxh64: "h".into(),
            sha256: "s".into(),
            simhash64: 0,
            etag: None,
            last_modified: None,
            recorded_at: recorded_at.into(),
            text: String::new(),
        })
    }

    #[test]
    fn loading_caps_entries_and_keeps_the_newest() {
        let mut loaded = BTreeMap::new();
        for index in 0..MAX_WATCH_ENTRIES + 5 {
            let stamp = format!("{:08}", index);
            loaded.insert(format!("k{index}"), snapshot("https://example.com", &stamp));
        }
        let capped = cap_loaded_entries(loaded);
        assert_eq!(capped.len(), MAX_WATCH_ENTRIES);
        assert!(!capped.contains_key("k0"), "the oldest entries are dropped");
        assert!(capped.contains_key(&format!("k{}", MAX_WATCH_ENTRIES + 4)));
    }

    #[test]
    fn oversized_watch_file_is_ignored_without_reading_it() {
        let path = std::env::temp_dir().join(format!(
            "rc-watch-oversized-{}-{}.json",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let file = std::fs::File::create(&path).expect("create");
        file.set_len(MAX_WATCH_FILE_BYTES + 1).expect("sparse len");
        drop(file);

        let store = WatchStore::new(Some(path.clone()));
        assert_eq!(store.count(), 0, "an oversized file must not be parsed");
        assert_eq!(
            std::fs::metadata(&path).expect("metadata").len(),
            MAX_WATCH_FILE_BYTES + 1,
            "an ignored file must not be rewritten"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn serialized_watch_keeps_newest_within_reload_limit() {
        let mut entries = BTreeMap::from([("new".into(), snapshot("new", "2"))]);
        let limit = serde_json::to_vec(&entries).unwrap().len();
        entries.insert("old".into(), snapshot("old", "1"));
        let data = serialize_watch(&entries, limit).unwrap();
        assert_eq!(data.len(), limit);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&data).unwrap()["new"]["url"],
            "new"
        );
    }
}
