//! Change monitoring with LCS line diff, keyed by `(url, only_main)`,
//! and optional atomic JSON snapshot persistence (zero database required).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use chrono::Utc;
use serde::{Deserialize, Serialize};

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
const MAX_DIFF_LINES: usize = 120;
const MAX_LCS_LINES: usize = 256;

#[derive(Clone)]
pub struct WatchStore {
    inner: Arc<RwLock<BTreeMap<String, StoredSnapshot>>>,
    path: Option<PathBuf>,
}

impl Default for WatchStore {
    fn default() -> Self {
        Self::new(None)
    }
}

impl WatchStore {
    pub fn new(persist_path: Option<PathBuf>) -> Self {
        let initial = persist_path
            .as_deref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice::<BTreeMap<String, StoredSnapshot>>(&b).ok())
            .unwrap_or_default();
        Self {
            inner: Arc::new(RwLock::new(initial)),
            path: persist_path,
        }
    }

    pub fn count(&self) -> usize {
        self.inner.read().expect("watch lock poisoned").len()
    }

    pub fn list(&self) -> Vec<String> {
        self.inner
            .read()
            .expect("watch lock poisoned")
            .values()
            .map(|s| s.url.clone())
            .collect()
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
        let key = format!("{}|{url}", u8::from(only_main));
        let simhash = rc_native::simhash64(content.as_bytes());
        let now = Utc::now().to_rfc3339();
        let preview = utf8_prefix(content, MAX_SNAP_TEXT_BYTES).to_string();
        let truncated_tail = content.len() > MAX_SNAP_TEXT_BYTES;

        let mut map = self.inner.write().expect("watch lock poisoned");
        let entry = match map.get(&key) {
            None => DiffEntry {
                url: url.to_string(),
                status: DiffStatus::FirstSeen,
                previous_at: None,
                recorded_at: now.clone(),
                hamming_distance: None,
                diff: None,
            },
            Some(prev) => {
                let dist = rc_native::hamming64(prev.simhash64, simhash);
                let same = prev.sha256 == sha256 && prev.xxh64 == xxh64;
                if same {
                    DiffEntry {
                        url: url.to_string(),
                        status: DiffStatus::Unchanged,
                        previous_at: Some(prev.recorded_at.clone()),
                        recorded_at: now.clone(),
                        hamming_distance: Some(dist),
                        diff: None,
                    }
                } else {
                    let raw_diff = lcs_unified_diff(&prev.text, &preview);
                    let diff = if raw_diff.is_empty() && truncated_tail {
                        "(change occurred beyond 64 KiB diff preview window)".to_string()
                    } else {
                        raw_diff
                    };
                    DiffEntry {
                        url: url.to_string(),
                        status: DiffStatus::Changed,
                        previous_at: Some(prev.recorded_at.clone()),
                        recorded_at: now.clone(),
                        hamming_distance: Some(dist),
                        diff: Some(diff),
                    }
                }
            }
        };

        map.insert(
            key,
            StoredSnapshot {
                url: url.to_string(),
                only_main,
                xxh64: xxh64.to_string(),
                sha256: sha256.to_string(),
                simhash64: simhash,
                recorded_at: now,
                text: preview,
            },
        );
        if let Some(path) = &self.path {
            let _ = save_atomic(path, &map);
        }
        entry
    }
}

fn save_atomic(path: &Path, map: &BTreeMap<String, StoredSnapshot>) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_vec(map)?;
    std::fs::write(&tmp, data)?;
    std::fs::rename(tmp, path)
}

fn utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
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
}
