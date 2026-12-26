//! Multi-key SHA-256 constant-time auth and bounded fixed-window rate limiting.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

const MAX_BUCKETS: usize = 4_096;
const WINDOW: Duration = Duration::from_secs(60);
const SWEEP_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Default)]
pub struct ApiAuth {
    key_hashes: Vec<[u8; 32]>,
}

impl ApiAuth {
    pub fn from_env() -> Self {
        let mut raw = Vec::new();
        if let Ok(single) = std::env::var("RUSTCRAWL_TOKEN")
            && !single.trim().is_empty()
        {
            raw.push(single.trim().to_string());
        }
        if let Ok(multi) = std::env::var("RUSTCRAWL_KEYS") {
            for part in multi.split(',') {
                let k = part.trim();
                if !k.is_empty() {
                    raw.push(k.to_string());
                }
            }
        }
        Self::from_keys(raw)
    }

    pub fn from_keys(keys: impl IntoIterator<Item = String>) -> Self {
        let key_hashes = keys
            .into_iter()
            .filter(|k| !k.is_empty())
            .map(|k| Sha256::digest(k.as_bytes()).into())
            .collect();
        Self { key_hashes }
    }

    pub fn is_enabled(&self) -> bool {
        !self.key_hashes.is_empty()
    }

    /// Returns a hashed bucket id if `supplied` matches any configured key in constant time.
    pub fn verify(&self, supplied: &str) -> Option<String> {
        let candidate: [u8; 32] = Sha256::digest(supplied.as_bytes()).into();
        let mut matched = false;
        let mut hit_idx = 0usize;
        for (idx, expected) in self.key_hashes.iter().enumerate() {
            let mut diff = 0u8;
            for (a, b) in candidate.iter().zip(expected.iter()) {
                diff |= a ^ b;
            }
            if diff == 0 {
                matched = true;
                hit_idx = idx;
            }
        }
        matched.then(|| format!("key:{hit_idx}"))
    }
}

struct Buckets {
    map: HashMap<String, (Instant, u32)>,
    last_sweep: Instant,
}

impl Buckets {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            last_sweep: Instant::now(),
        }
    }

    fn has_room(&mut self, now: Instant) -> bool {
        // Throttled so a flood of new keys cannot force a full scan per request.
        if self.map.len() >= MAX_BUCKETS && now.duration_since(self.last_sweep) >= SWEEP_INTERVAL {
            self.last_sweep = now;
            self.map
                .retain(|_, (ts, _)| now.duration_since(*ts) < WINDOW);
        }
        self.map.len() < MAX_BUCKETS
    }
}

pub struct RateLimiter {
    limit_per_min: Option<u32>,
    buckets: Mutex<Buckets>,
    // Kept apart so failed logins cannot crowd authenticated keys out of `buckets`.
    failures: Mutex<Buckets>,
}

impl RateLimiter {
    pub fn from_env() -> Self {
        let limit = std::env::var("RUSTCRAWL_RATE_LIMIT")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .filter(|&n| n > 0);
        Self::new(limit)
    }

    pub fn new(limit_per_min: Option<u32>) -> Self {
        Self {
            limit_per_min,
            buckets: Mutex::new(Buckets::new()),
            failures: Mutex::new(Buckets::new()),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.limit_per_min.is_some()
    }

    /// Counts failed logins; a locked-out bucket is refused even if `succeeded`.
    pub fn check_auth(&self, bucket: &str, succeeded: bool) -> Result<(), u64> {
        let Some(limit) = self.limit_per_min else {
            return Ok(());
        };
        let now = Instant::now();
        let mut failures = self.failures.lock().expect("rate limiter poisoned");
        if let Some(&(since, count)) = failures.map.get(bucket) {
            let elapsed = now.duration_since(since);
            if elapsed >= WINDOW {
                failures.map.remove(bucket);
            } else if count >= limit {
                return Err(WINDOW.saturating_sub(elapsed).as_secs().max(1));
            }
        }
        if succeeded {
            return Ok(());
        }
        if let Some(entry) = failures.map.get_mut(bucket) {
            entry.1 += 1;
        } else if failures.has_room(now) {
            failures.map.insert(bucket.to_string(), (now, 1));
        } else {
            return Err(5);
        }
        Ok(())
    }

    /// Returns `Ok(())` when allowed or `Err(retry_after_secs)` when throttled.
    pub fn check(&self, bucket: &str) -> Result<(), u64> {
        let Some(limit) = self.limit_per_min else {
            return Ok(());
        };
        let now = Instant::now();
        let mut buckets = self.buckets.lock().expect("rate limiter poisoned");
        // Looked up first so known keys do not allocate.
        if let Some(entry) = buckets.map.get_mut(bucket) {
            return count_hit(entry, now, limit);
        }
        if !buckets.has_room(now) {
            return Err(5);
        }
        let entry = buckets.map.entry(bucket.to_string()).or_insert((now, 0));
        count_hit(entry, now, limit)
    }
}

fn count_hit(entry: &mut (Instant, u32), now: Instant, limit: u32) -> Result<(), u64> {
    let elapsed = now.duration_since(entry.0);
    if elapsed >= WINDOW {
        *entry = (now, 1);
        return Ok(());
    }
    if entry.1 >= limit {
        return Err(WINDOW.saturating_sub(elapsed).as_secs().max(1));
    }
    entry.1 += 1;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_key_auth_and_rate_limiter_work() {
        let auth = ApiAuth::from_keys(["alpha".into(), "beta".into()]);
        assert_eq!(auth.verify("alpha").as_deref(), Some("key:0"));
        assert_eq!(auth.verify("beta").as_deref(), Some("key:1"));
        assert!(auth.verify("gamma").is_none());

        let rl = RateLimiter::new(Some(2));
        assert!(rl.check("key:0").is_ok());
        assert!(rl.check("key:0").is_ok());
        assert!(rl.check("key:0").is_err());
        assert!(rl.check("key:1").is_ok());
    }
}
