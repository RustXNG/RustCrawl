//! Embedded SQLite WAL cache for pages, WAF cookies, host identity, learned
//! API shortcuts, and short-body verification.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::cdp::shingle_containment;

/// Default freshness window for a cached page, in seconds.
pub const DEFAULT_MAX_AGE_SECS: i64 = 24 * 3600;
/// Learned host identity is reused for a week.
pub const IDENTITY_TTL_SECS: i64 = 7 * 24 * 3600;
/// Learned API shortcuts survive a week of reuse.
pub const API_SHORTCUT_TTL_SECS: i64 = 7 * 24 * 3600;
/// A body proven too short to be useful is remembered for a day.
pub const SHORT_BODY_TTL_SECS: i64 = 24 * 3600;
/// Minimum containability for a learned API body to still describe the page.
pub const API_SHORTCUT_MIN_CONTAINMENT: f32 = 0.6;

const BUSY_TIMEOUT_MS: u32 = 5000;

/// How the caller wants the cache consulted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CachePolicy {
    /// Read and write with [`DEFAULT_MAX_AGE_SECS`].
    Default,
    /// Read and write, treating entries older than `hours` as absent.
    MaxAgeHours(i64),
    /// Skip the read, overwrite on write.
    Refresh,
    /// Never touch the network; absent entries are errors at the call site.
    CacheOnly,
    /// Bypass the cache entirely.
    Disabled,
}

impl CachePolicy {
    /// Returns `true` when the cache may be read.
    pub fn reads(self) -> bool {
        !matches!(self, CachePolicy::Refresh | CachePolicy::Disabled)
    }

    /// Returns `true` when a fetched page may be stored.
    pub fn writes(self) -> bool {
        !matches!(self, CachePolicy::CacheOnly | CachePolicy::Disabled)
    }

    /// Returns the maximum accepted age in seconds, `None` when unreadable.
    pub fn max_age_secs(self) -> Option<i64> {
        match self {
            CachePolicy::Default => Some(DEFAULT_MAX_AGE_SECS),
            CachePolicy::MaxAgeHours(hours) => Some(hours.max(0).saturating_mul(3600)),
            CachePolicy::CacheOnly => Some(i64::MAX),
            CachePolicy::Refresh | CachePolicy::Disabled => None,
        }
    }
}

/// A stored page row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedPage {
    pub url: String,
    /// `true` only for pages fetched after public-address validation.
    pub public_only: bool,
    pub status: u16,
    pub content_type: String,
    pub final_url: String,
    pub title: String,
    pub markdown: String,
    pub meta_json: String,
    pub fetched_at: i64,
}

/// A WAF clearance cookie captured for one host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WafCookie {
    pub host: String,
    pub cookie_header: String,
    pub user_agent: String,
    pub expires_at: i64,
}

/// A learned page → JSON API shortcut, with the page fingerprint it was learned on.
#[derive(Debug, Clone, PartialEq)]
pub struct ApiShortcut {
    pub page_url: String,
    pub api_url: String,
    pub shingles: Vec<u64>,
    pub min_chars: usize,
    pub learned_at: i64,
}

/// SQLite cache handle. Cheap to clone per task through a new [`Cache::open`].
pub struct Cache {
    conn: Connection,
    path: PathBuf,
}

#[cfg(unix)]
fn secure_cache_files(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let validate = |meta: &std::fs::Metadata| {
        if !meta.is_file() || meta.uid() != uid || meta.nlink() != 1 {
            return Err(std::io::Error::other("unsafe cache file"));
        }
        Ok(meta.mode() & 0o7777 == 0o600)
    };
    for suffix in ["", "-wal", "-shm"] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        // Closing a second descriptor can release SQLite's process-wide POSIX locks.
        match std::fs::symlink_metadata(&name) {
            Ok(meta) if validate(&meta)? => continue,
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if !suffix.is_empty() {
                    continue;
                }
            }
            Err(err) => return Err(err),
        }
        let file = match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(suffix.is_empty())
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(name)
        {
            Err(err) if !suffix.is_empty() && err.kind() == std::io::ErrorKind::NotFound => {
                continue;
            }
            result => result?,
        };
        if !validate(&file.metadata()?)? {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(())
}

impl Cache {
    /// Opens (creating if needed) the database at `path`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref().to_path_buf();
        let path = if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder
                .create(parent)
                .map_err(|err| format!("cache dir {}: {err}", parent.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let meta = parent
                    .symlink_metadata()
                    .map_err(|err| format!("cache dir: {err}"))?;
                // SAFETY: geteuid has no preconditions.
                let uid = unsafe { libc::geteuid() };
                let sticky = meta.mode() & 0o1000 != 0;
                if !meta.is_dir()
                    || (meta.uid() != uid && !(meta.uid() == 0 && sticky))
                    || (meta.mode() & 0o022 != 0 && !sticky)
                {
                    return Err("unsafe cache directory".into());
                }
            }
            // Canonicalize parent so OS ancestor symlinks (e.g. macOS /var -> /private/var)
            // do not cause SQLITE_OPEN_NOFOLLOW to reject a valid database file.
            let canon_parent = std::fs::canonicalize(parent)
                .map_err(|err| format!("cache dir {}: {err}", parent.display()))?;
            match path.file_name() {
                Some(name) => canon_parent.join(name),
                None => path,
            }
        } else {
            path
        };
        #[cfg(unix)]
        secure_cache_files(&path).map_err(|err| format!("cache files: {err}"))?;
        let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
            | rusqlite::OpenFlags::SQLITE_OPEN_CREATE
            | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let conn = Connection::open_with_flags(&path, flags)
            .map_err(|err| format!("open cache: {err}"))?;
        // WAL keeps concurrent readers from blocking a writer; NORMAL is safe with WAL.
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(|err| format!("journal_mode: {err}"))?;
        conn.pragma_update(None, "synchronous", "NORMAL")
            .map_err(|err| format!("synchronous: {err}"))?;
        conn.busy_timeout(std::time::Duration::from_millis(BUSY_TIMEOUT_MS.into()))
            .map_err(|err| format!("busy_timeout: {err}"))?;
        conn.execute_batch(SCHEMA)
            .map_err(|err| format!("schema: {err}"))?;
        add_public_only_columns(&conn)?;
        #[cfg(unix)]
        secure_cache_files(&path).map_err(|err| format!("cache files: {err}"))?;
        Ok(Self { conn, path })
    }

    /// Opens the default database, honouring an optional override directory.
    pub fn open_default(cache_dir: Option<&Path>) -> Result<Self, String> {
        Self::open(Self::default_path(cache_dir))
    }

    /// Resolves `$XDG_CACHE_HOME/rustcrawl/cache.db`, else `~/.cache/...`.
    pub fn default_path(cache_dir: Option<&Path>) -> PathBuf {
        let dir = match cache_dir {
            Some(dir) => dir.to_path_buf(),
            None => default_cache_dir(),
        };
        dir.join("cache.db")
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns a cached page, never returning private rows to public-only callers.
    pub fn get_page(
        &self,
        url: &str,
        public_only: bool,
        max_age_secs: i64,
    ) -> Result<Option<CachedPage>, String> {
        self.get_page_at(url, public_only, max_age_secs, now_secs())
    }

    fn get_page_at(
        &self,
        url: &str,
        public_only: bool,
        max_age_secs: i64,
        now: i64,
    ) -> Result<Option<CachedPage>, String> {
        let oldest = now.saturating_sub(max_age_secs);
        let row = self
            .conn
            .query_row(
                // Row-level isolation: a public-only caller may only see public rows.
                "SELECT url, public_only, status, content_type, final_url, title, markdown, meta_json, fetched_at
                 FROM pages WHERE url = ?1 AND fetched_at > ?2 AND (public_only = 1 OR ?3 = 0)",
                params![url, oldest, i64::from(public_only)],
                |row| {
                    Ok(CachedPage {
                        url: row.get(0)?,
                        public_only: row.get::<_, i64>(1)? != 0,
                        status: row.get::<_, i64>(2)? as u16,
                        content_type: row.get(3)?,
                        final_url: row.get(4)?,
                        title: row.get(5)?,
                        markdown: row.get(6)?,
                        meta_json: row.get(7)?,
                        fetched_at: row.get(8)?,
                    })
                },
            )
            .optional()
            .map_err(|err| format!("get_page: {err}"))?;
        Ok(row)
    }

    /// Inserts or replaces a page row.
    pub fn put_page(&self, page: &CachedPage) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO pages (url, public_only, status, content_type, final_url, title, markdown, meta_json, fetched_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(url) DO UPDATE SET
                     public_only = excluded.public_only,
                     status = excluded.status,
                     content_type = excluded.content_type,
                     final_url = excluded.final_url,
                     title = excluded.title,
                     markdown = excluded.markdown,
                     meta_json = excluded.meta_json,
                     fetched_at = excluded.fetched_at",
                params![
                    page.url,
                    i64::from(page.public_only),
                    i64::from(page.status),
                    page.content_type,
                    page.final_url,
                    page.title,
                    page.markdown,
                    page.meta_json,
                    page.fetched_at,
                ],
            )
            .map_err(|err| format!("put_page: {err}"))?;
        Ok(())
    }

    /// Stores the WAF clearance header captured for `host`.
    pub fn put_waf_cookie(
        &self,
        host: &str,
        cookie_header: &str,
        user_agent: &str,
        ttl_secs: i64,
        public_only: bool,
    ) -> Result<(), String> {
        self.put_waf_cookie_at(
            host,
            cookie_header,
            user_agent,
            ttl_secs,
            public_only,
            now_secs(),
        )
    }

    fn put_waf_cookie_at(
        &self,
        host: &str,
        cookie_header: &str,
        user_agent: &str,
        ttl_secs: i64,
        public_only: bool,
        now: i64,
    ) -> Result<(), String> {
        self.conn
            .execute(
                // A private capture downgrades the row, as `pages` does.
                "INSERT INTO waf_cookies (host, cookie_header, user_agent, expires_at, public_only)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(host) DO UPDATE SET
                     cookie_header = excluded.cookie_header,
                     user_agent = excluded.user_agent,
                     expires_at = excluded.expires_at,
                     public_only = excluded.public_only",
                params![
                    host,
                    cookie_header,
                    user_agent,
                    now.saturating_add(ttl_secs.max(0)),
                    i64::from(public_only)
                ],
            )
            .map_err(|err| format!("put_waf_cookie: {err}"))?;
        Ok(())
    }

    /// Returns the unexpired clearance header for `host`.
    pub fn get_waf_cookie(
        &self,
        host: &str,
        public_only: bool,
    ) -> Result<Option<WafCookie>, String> {
        self.get_waf_cookie_at(host, public_only, now_secs())
    }

    fn get_waf_cookie_at(
        &self,
        host: &str,
        public_only: bool,
        now: i64,
    ) -> Result<Option<WafCookie>, String> {
        self.conn
            .query_row(
                "SELECT host, cookie_header, user_agent, expires_at
                 FROM waf_cookies WHERE host = ?1 AND expires_at > ?2 AND (public_only = 1 OR ?3 = 0)",
                params![host, now, i64::from(public_only)],
                |row| {
                    Ok(WafCookie {
                        host: row.get(0)?,
                        cookie_header: row.get(1)?,
                        user_agent: row.get(2)?,
                        expires_at: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(|err| format!("get_waf_cookie: {err}"))
    }

    /// Records the identity strategy that worked for a host.
    pub fn put_host_identity(
        &self,
        host: &str,
        identity: &str,
        public_only: bool,
    ) -> Result<(), String> {
        self.put_host_identity_at(host, identity, public_only, now_secs())
    }

    fn put_host_identity_at(
        &self,
        host: &str,
        identity: &str,
        public_only: bool,
        now: i64,
    ) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO host_identity (host, identity, learned_at, public_only)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(host) DO UPDATE SET
                     identity = excluded.identity,
                     learned_at = excluded.learned_at,
                     public_only = excluded.public_only",
                params![host, identity, now, i64::from(public_only)],
            )
            .map_err(|err| format!("put_host_identity: {err}"))?;
        Ok(())
    }

    /// Returns a learned identity younger than [`IDENTITY_TTL_SECS`].
    pub fn get_host_identity(
        &self,
        host: &str,
        public_only: bool,
    ) -> Result<Option<String>, String> {
        self.get_host_identity_at(host, public_only, now_secs())
    }

    fn get_host_identity_at(
        &self,
        host: &str,
        public_only: bool,
        now: i64,
    ) -> Result<Option<String>, String> {
        let oldest = now.saturating_sub(IDENTITY_TTL_SECS);
        self.conn
            .query_row(
                "SELECT identity FROM host_identity
                 WHERE host = ?1 AND learned_at > ?2 AND (public_only = 1 OR ?3 = 0)",
                params![host, oldest, i64::from(public_only)],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|err| format!("get_host_identity: {err}"))
    }

    /// Learns that `page_url` exposes its content through `api_url`.
    pub fn put_api_shortcut(
        &self,
        page_url: &str,
        api_url: &str,
        shingles: &[u64],
        min_chars: usize,
        public_only: bool,
    ) -> Result<(), String> {
        self.put_api_shortcut_at(
            page_url,
            api_url,
            shingles,
            min_chars,
            public_only,
            now_secs(),
        )
    }

    fn put_api_shortcut_at(
        &self,
        page_url: &str,
        api_url: &str,
        shingles: &[u64],
        min_chars: usize,
        public_only: bool,
        now: i64,
    ) -> Result<(), String> {
        let encoded =
            serde_json::to_string(shingles).map_err(|err| format!("encode shingles: {err}"))?;
        self.conn
            .execute(
                "INSERT INTO api_shortcuts (page_url, api_url, shingles_json, min_chars, learned_at, public_only)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(page_url) DO UPDATE SET
                     api_url = excluded.api_url,
                     shingles_json = excluded.shingles_json,
                     min_chars = excluded.min_chars,
                     learned_at = excluded.learned_at,
                     public_only = excluded.public_only",
                params![
                    page_url,
                    api_url,
                    encoded,
                    min_chars as i64,
                    now,
                    i64::from(public_only)
                ],
            )
            .map_err(|err| format!("put_api_shortcut: {err}"))?;
        Ok(())
    }

    /// Returns a fresh shortcut without validating shingles yet.
    pub fn peek_api_shortcut(
        &self,
        page_url: &str,
        public_only: bool,
    ) -> Result<Option<ApiShortcut>, String> {
        self.peek_api_shortcut_at(page_url, public_only, now_secs())
    }

    /// Deletes a stale or drifted API shortcut.
    pub fn delete_api_shortcut(&self, page_url: &str) -> Result<(), String> {
        self.conn
            .execute(
                "DELETE FROM api_shortcuts WHERE page_url = ?1",
                params![page_url],
            )
            .map_err(|err| format!("delete_api_shortcut: {err}"))?;
        Ok(())
    }

    fn peek_api_shortcut_at(
        &self,
        page_url: &str,
        public_only: bool,
        now: i64,
    ) -> Result<Option<ApiShortcut>, String> {
        let oldest = now.saturating_sub(API_SHORTCUT_TTL_SECS);
        let stored = self
            .conn
            .query_row(
                "SELECT page_url, api_url, shingles_json, min_chars, learned_at
                 FROM api_shortcuts
                 WHERE page_url = ?1 AND learned_at > ?2 AND (public_only = 1 OR ?3 = 0)",
                params![page_url, oldest, i64::from(public_only)],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, i64>(4)?,
                    ))
                },
            )
            .optional()
            .map_err(|err| format!("peek_api_shortcut: {err}"))?;
        let Some((page_url, api_url, encoded, min_chars, learned_at)) = stored else {
            return Ok(None);
        };
        let learned: Vec<u64> = serde_json::from_str(&encoded).unwrap_or_default();
        Ok(Some(ApiShortcut {
            page_url,
            api_url,
            shingles: learned,
            min_chars: min_chars.max(0) as usize,
            learned_at,
        }))
    }

    /// Returns a shortcut only when it is fresh and still matches the page.
    ///
    /// `page_shingles` come from the current page body; a drifted page (below
    /// [`API_SHORTCUT_MIN_CONTAINMENT`]) invalidates the shortcut instead of
    /// silently serving an API that no longer describes it.
    pub fn get_api_shortcut(
        &self,
        page_url: &str,
        page_shingles: &[u64],
        public_only: bool,
    ) -> Result<Option<ApiShortcut>, String> {
        self.get_api_shortcut_at(page_url, page_shingles, public_only, now_secs())
    }

    fn get_api_shortcut_at(
        &self,
        page_url: &str,
        page_shingles: &[u64],
        public_only: bool,
        now: i64,
    ) -> Result<Option<ApiShortcut>, String> {
        let Some(shortcut) = self.peek_api_shortcut_at(page_url, public_only, now)? else {
            return Ok(None);
        };
        if shingle_containment(page_shingles, &shortcut.shingles) < API_SHORTCUT_MIN_CONTAINMENT {
            // Page drifted; drop the stale row so it is not re-checked next run.
            let _ = self.delete_api_shortcut(&shortcut.page_url);
            return Ok(None);
        }
        Ok(Some(shortcut))
    }

    /// Remembers that `url` rendered a short body with this content hash.
    pub fn put_short_body(
        &self,
        url: &str,
        body_hash: &str,
        public_only: bool,
    ) -> Result<(), String> {
        self.put_short_body_at(url, body_hash, public_only, now_secs())
    }

    fn put_short_body_at(
        &self,
        url: &str,
        body_hash: &str,
        public_only: bool,
        now: i64,
    ) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO short_body_hashes (url, body_hash, verified_at, public_only)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(url) DO UPDATE SET
                     body_hash = excluded.body_hash,
                     verified_at = excluded.verified_at,
                     public_only = excluded.public_only",
                params![url, body_hash, now, i64::from(public_only)],
            )
            .map_err(|err| format!("put_short_body: {err}"))?;
        Ok(())
    }

    /// Returns `true` when the same short body was seen within [`SHORT_BODY_TTL_SECS`].
    pub fn is_short_body(
        &self,
        url: &str,
        body_hash: &str,
        public_only: bool,
    ) -> Result<bool, String> {
        self.is_short_body_at(url, body_hash, public_only, now_secs())
    }

    fn is_short_body_at(
        &self,
        url: &str,
        body_hash: &str,
        public_only: bool,
        now: i64,
    ) -> Result<bool, String> {
        let oldest = now.saturating_sub(SHORT_BODY_TTL_SECS);
        let hit: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM short_body_hashes
                 WHERE url = ?1 AND body_hash = ?2 AND verified_at > ?3 AND (public_only = 1 OR ?4 = 0)",
                params![url, body_hash, oldest, i64::from(public_only)],
                |row| row.get(0),
            )
            .optional()
            .map_err(|err| format!("is_short_body: {err}"))?;
        Ok(hit.is_some())
    }

    /// Drops rows past their TTL. Returns the number of deleted rows.
    pub fn purge_expired(&self) -> Result<usize, String> {
        let now = now_secs();
        let mut removed = 0usize;
        removed += self
            .conn
            .execute(
                "DELETE FROM waf_cookies WHERE expires_at <= ?1",
                params![now],
            )
            .map_err(|err| format!("purge waf_cookies: {err}"))?;
        removed += self
            .conn
            .execute(
                "DELETE FROM host_identity WHERE learned_at < ?1",
                params![now.saturating_sub(IDENTITY_TTL_SECS)],
            )
            .map_err(|err| format!("purge host_identity: {err}"))?;
        removed += self
            .conn
            .execute(
                "DELETE FROM api_shortcuts WHERE learned_at < ?1",
                params![now.saturating_sub(API_SHORTCUT_TTL_SECS)],
            )
            .map_err(|err| format!("purge api_shortcuts: {err}"))?;
        removed += self
            .conn
            .execute(
                "DELETE FROM short_body_hashes WHERE verified_at < ?1",
                params![now.saturating_sub(SHORT_BODY_TTL_SECS)],
            )
            .map_err(|err| format!("purge short_body_hashes: {err}"))?;
        Ok(removed)
    }

    /// Deletes every cached row, keeping the schema.
    pub fn clear(&self) -> Result<(), String> {
        self.conn
            .execute_batch(
                "DELETE FROM pages;
                 DELETE FROM waf_cookies;
                 DELETE FROM host_identity;
                 DELETE FROM api_shortcuts;
                 DELETE FROM short_body_hashes;",
            )
            .map_err(|err| format!("clear cache: {err}"))
    }

    /// Returns the number of stored pages.
    pub fn page_count(&self) -> Result<usize, String> {
        self.conn
            .query_row("SELECT COUNT(*) FROM pages", [], |row| row.get::<_, i64>(0))
            .map(|count| count.max(0) as usize)
            .map_err(|err| format!("page_count: {err}"))
    }
}

/// Returns `$XDG_CACHE_HOME/rustcrawl`, else `~/.cache/rustcrawl`.
pub fn default_cache_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_CACHE_HOME").filter(|value| !value.is_empty()) {
        return PathBuf::from(dir).join("rustcrawl");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) {
        return PathBuf::from(home).join(".cache").join("rustcrawl");
    }
    #[cfg(unix)]
    // SAFETY: geteuid has no preconditions.
    let name = format!("rustcrawl-cache-{}", unsafe { libc::geteuid() });
    #[cfg(not(unix))]
    let name = "rustcrawl-cache";
    std::env::temp_dir().join(name)
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0)
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS pages (
    url TEXT PRIMARY KEY,
    public_only INTEGER NOT NULL,
    status INTEGER NOT NULL,
    content_type TEXT NOT NULL,
    final_url TEXT NOT NULL,
    title TEXT NOT NULL,
    markdown TEXT NOT NULL,
    meta_json TEXT NOT NULL,
    fetched_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS pages_fetched_at ON pages(fetched_at);
CREATE TABLE IF NOT EXISTS waf_cookies (
    host TEXT PRIMARY KEY,
    cookie_header TEXT NOT NULL,
    user_agent TEXT NOT NULL,
    expires_at INTEGER NOT NULL,
    public_only INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS host_identity (
    host TEXT PRIMARY KEY,
    identity TEXT NOT NULL,
    learned_at INTEGER NOT NULL,
    public_only INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS api_shortcuts (
    page_url TEXT PRIMARY KEY,
    api_url TEXT NOT NULL,
    shingles_json TEXT NOT NULL,
    min_chars INTEGER NOT NULL,
    learned_at INTEGER NOT NULL,
    public_only INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS short_body_hashes (
    url TEXT PRIMARY KEY,
    body_hash TEXT NOT NULL,
    verified_at INTEGER NOT NULL,
    public_only INTEGER NOT NULL DEFAULT 0
);
";

/// Tables that grew a `public_only` column after their first release.
const PUBLIC_ONLY_TABLES: [&str; 4] = [
    "waf_cookies",
    "host_identity",
    "api_shortcuts",
    "short_body_hashes",
];

/// Adds `public_only` to pre-existing tables; a duplicate column means migrated.
fn add_public_only_columns(conn: &Connection) -> Result<(), String> {
    for table in PUBLIC_ONLY_TABLES {
        let sql = format!("ALTER TABLE {table} ADD COLUMN public_only INTEGER NOT NULL DEFAULT 0");
        match conn.execute_batch(&sql) {
            Ok(()) => {}
            Err(err) if err.to_string().contains("duplicate column name") => {}
            Err(err) => return Err(format!("migrate {table}: {err}")),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempCache {
        cache: Cache,
        path: PathBuf,
    }

    impl TempCache {
        fn new(tag: &str) -> Self {
            let mut nonce = [0u8; 6];
            getrandom::fill(&mut nonce).expect("OS RNG unavailable");
            let name: String = nonce.iter().map(|byte| format!("{byte:02x}")).collect();
            let path = std::env::temp_dir()
                .join(format!("rc-cache-{tag}-{}-{name}.db", std::process::id()));
            let cache = Cache::open(&path).expect("open cache");
            Self { cache, path }
        }
    }

    impl Drop for TempCache {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
            }
        }
    }

    fn page(url: &str, public_only: bool, fetched_at: i64) -> CachedPage {
        CachedPage {
            url: url.to_string(),
            public_only,
            status: 200,
            content_type: "text/html".into(),
            final_url: url.to_string(),
            title: "Title".into(),
            markdown: "# Title\n\nbody".into(),
            meta_json: "{}".into(),
            fetched_at,
        }
    }

    #[cfg(unix)]
    #[test]
    fn cache_paths_are_private_and_reject_symlinks() {
        use std::os::unix::fs::{MetadataExt, symlink};
        let mut nonce = [0u8; 8];
        getrandom::fill(&mut nonce).unwrap();
        let dir = std::env::temp_dir().join(format!("rc-private-{}", u64::from_ne_bytes(nonce)));
        let path = dir.join("cache.db");
        let cache = Cache::open(&path).unwrap();
        assert_eq!(dir.metadata().unwrap().mode() & 0o777, 0o700);
        for suffix in ["", "-wal", "-shm"] {
            assert_eq!(
                dir.join(format!("cache.db{suffix}"))
                    .metadata()
                    .unwrap()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        drop(cache);
        for suffix in ["", "-wal", "-shm"] {
            let link = dir.join(format!("other.db{suffix}"));
            symlink(&path, &link).unwrap();
            assert!(Cache::open(dir.join("other.db")).is_err());
            std::fs::remove_file(link).unwrap();
        }
        // OS ancestor symlinks (such as macOS /var -> /private/var) must succeed,
        // while a symlinked immediate parent directory is still rejected.
        let alias = std::env::temp_dir().join(format!("rc-alias-{}", u64::from_ne_bytes(nonce)));
        symlink(&dir, &alias).unwrap();
        assert!(Cache::open(alias.join("direct.db")).is_err());
        let nested = alias.join("sub").join("nested.db");
        let nested_cache = Cache::open(&nested).unwrap();
        drop(nested_cache);
        std::fs::remove_file(&alias).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn opens_with_wal_and_busy_timeout() {
        let temp = TempCache::new("wal");
        let mode: String = temp
            .cache
            .conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .expect("pragma");
        assert_eq!(mode.to_lowercase(), "wal");
        let timeout: i64 = temp
            .cache
            .conn
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .expect("pragma");
        assert_eq!(timeout, BUSY_TIMEOUT_MS as i64);
    }

    #[test]
    fn default_path_follows_xdg_then_home() {
        let explicit = Cache::default_path(Some(Path::new("/tmp/custom-cache")));
        assert_eq!(explicit, PathBuf::from("/tmp/custom-cache/cache.db"));
        let fallback = Cache::default_path(None);
        assert!(fallback.ends_with("cache.db"));
        assert!(
            fallback
                .parent()
                .is_some_and(|parent| parent.ends_with("rustcrawl"))
        );
    }

    #[test]
    fn public_only_never_returns_private_rows() {
        let temp = TempCache::new("public");
        let now = now_secs();
        temp.cache
            .put_page(&page("https://a.test/p", false, now))
            .unwrap();
        assert!(
            temp.cache
                .get_page_at("https://a.test/p", true, 3600, now)
                .unwrap()
                .is_none(),
            "a public-only caller must not see a private row"
        );
        assert!(
            temp.cache
                .get_page_at("https://a.test/p", false, 3600, now)
                .unwrap()
                .is_some()
        );
        temp.cache
            .put_page(&page("https://a.test/p", true, now))
            .unwrap();
        assert!(
            temp.cache
                .get_page_at("https://a.test/p", true, 3600, now)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn private_row_overwrite_downgrades_public_flag() {
        let temp = TempCache::new("downgrade");
        let now = now_secs();
        temp.cache
            .put_page(&page("https://a.test/p", true, now))
            .unwrap();
        temp.cache
            .put_page(&page("https://a.test/p", false, now))
            .unwrap();
        assert!(
            temp.cache
                .get_page_at("https://a.test/p", true, 3600, now)
                .unwrap()
                .is_none(),
            "the stored flag must track the latest fetch, not the first one"
        );
    }

    #[test]
    fn page_ttl_expires() {
        let temp = TempCache::new("ttl");
        let now = now_secs();
        temp.cache
            .put_page(&page("https://a.test/ttl", true, now - 100))
            .unwrap();
        assert!(
            temp.cache
                .get_page_at("https://a.test/ttl", true, 50, now)
                .unwrap()
                .is_none()
        );
        assert!(
            temp.cache
                .get_page_at("https://a.test/ttl", true, 200, now)
                .unwrap()
                .is_some()
        );
        assert_eq!(temp.cache.page_count().unwrap(), 1);
    }

    #[test]
    fn policy_maps_to_read_write_and_age() {
        assert!(CachePolicy::Default.reads() && CachePolicy::Default.writes());
        assert!(!CachePolicy::Refresh.reads() && CachePolicy::Refresh.writes());
        assert!(CachePolicy::CacheOnly.reads() && !CachePolicy::CacheOnly.writes());
        assert!(!CachePolicy::Disabled.reads() && !CachePolicy::Disabled.writes());
        assert_eq!(CachePolicy::MaxAgeHours(3).max_age_secs(), Some(10800));
        assert_eq!(CachePolicy::CacheOnly.max_age_secs(), Some(i64::MAX));
        assert_eq!(CachePolicy::Disabled.max_age_secs(), None);
    }

    #[test]
    fn waf_cookie_round_trip_and_expiry() {
        let temp = TempCache::new("waf");
        let now = now_secs();
        temp.cache
            .put_waf_cookie_at("a.test", "cf_clearance=abc", "UA/1", 600, true, now)
            .unwrap();
        let hit = temp
            .cache
            .get_waf_cookie_at("a.test", true, now + 5)
            .unwrap()
            .expect("fresh cookie");
        assert_eq!(hit.cookie_header, "cf_clearance=abc");
        assert_eq!(hit.user_agent, "UA/1");
        assert_eq!(hit.expires_at, now + 600);
        assert!(
            temp.cache
                .get_waf_cookie_at("a.test", true, now + 601)
                .unwrap()
                .is_none()
        );
        assert!(
            temp.cache
                .get_waf_cookie_at("other.test", true, now)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn private_waf_cookie_never_leaks_to_public_callers() {
        let temp = TempCache::new("waf-private");
        let now = now_secs();
        temp.cache
            .put_waf_cookie_at("a.test", "cf_clearance=secret", "UA/1", 600, false, now)
            .unwrap();
        assert!(
            temp.cache
                .get_waf_cookie_at("a.test", true, now)
                .unwrap()
                .is_none(),
            "a public caller must not receive a clearance cookie minted privately"
        );
        assert!(
            temp.cache
                .get_waf_cookie_at("a.test", false, now)
                .unwrap()
                .is_some()
        );
        // A later private capture must not leave an earlier public flag in place.
        temp.cache
            .put_waf_cookie_at("a.test", "cf_clearance=public", "UA/1", 600, true, now)
            .unwrap();
        assert!(
            temp.cache
                .get_waf_cookie_at("a.test", true, now)
                .unwrap()
                .is_some()
        );
        temp.cache
            .put_waf_cookie_at("a.test", "cf_clearance=secret", "UA/1", 600, false, now)
            .unwrap();
        assert!(
            temp.cache
                .get_waf_cookie_at("a.test", true, now)
                .unwrap()
                .is_none(),
            "a private overwrite must downgrade the row"
        );
    }

    #[test]
    fn host_identity_expires_after_a_week() {
        let temp = TempCache::new("identity");
        let now = now_secs();
        temp.cache
            .put_host_identity_at("a.test", "chrome-headed", true, now)
            .unwrap();
        assert_eq!(
            temp.cache
                .get_host_identity_at("a.test", true, now + 60)
                .unwrap(),
            Some("chrome-headed".to_string())
        );
        assert!(
            temp.cache
                .get_host_identity_at("a.test", true, now + IDENTITY_TTL_SECS)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn private_host_identity_never_leaks_to_public_callers() {
        let temp = TempCache::new("identity-private");
        let now = now_secs();
        temp.cache
            .put_host_identity_at("a.test", "chrome-headed", false, now)
            .unwrap();
        assert!(
            temp.cache
                .get_host_identity_at("a.test", true, now)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            temp.cache
                .get_host_identity_at("a.test", false, now)
                .unwrap(),
            Some("chrome-headed".to_string())
        );
    }

    #[test]
    fn api_shortcut_validates_shingle_containment() {
        let temp = TempCache::new("shortcut");
        let now = now_secs();
        let page_body: Vec<u64> = (0..40).map(|value| value * 7919).collect();
        temp.cache
            .put_api_shortcut_at(
                "https://a.test/p",
                "https://a.test/api",
                &page_body,
                1200,
                true,
                now,
            )
            .unwrap();

        let same = temp
            .cache
            .get_api_shortcut_at("https://a.test/p", &page_body, true, now)
            .unwrap()
            .expect("shortcut valid on an unchanged page");
        assert_eq!(same.api_url, "https://a.test/api");
        assert_eq!(same.min_chars, 1200);

        let drifted: Vec<u64> = (0..40).map(|value| value + 1_000_003).collect();
        assert!(
            temp.cache
                .get_api_shortcut_at("https://a.test/p", &drifted, true, now)
                .unwrap()
                .is_none(),
            "a drifted page invalidates the learned shortcut"
        );
        assert!(
            temp.cache
                .get_api_shortcut_at("https://a.test/p", &page_body, true, now)
                .unwrap()
                .is_none(),
            "the invalidated row is deleted"
        );
    }

    #[test]
    fn private_api_shortcut_never_leaks_to_public_callers() {
        let temp = TempCache::new("shortcut-private");
        let now = now_secs();
        let shingles: Vec<u64> = (0..30).map(|value| value * 31).collect();
        temp.cache
            .put_api_shortcut_at(
                "https://a.test/p",
                "https://a.test/internal-api",
                &shingles,
                400,
                false,
                now,
            )
            .unwrap();
        assert!(
            temp.cache
                .peek_api_shortcut_at("https://a.test/p", true, now)
                .unwrap()
                .is_none(),
            "a public caller must not learn an API endpoint discovered privately"
        );
        assert!(
            temp.cache
                .get_api_shortcut_at("https://a.test/p", &shingles, true, now)
                .unwrap()
                .is_none()
        );
        assert!(
            temp.cache
                .peek_api_shortcut_at("https://a.test/p", false, now)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn api_shortcut_expires() {
        let temp = TempCache::new("shortcut-ttl");
        let now = now_secs();
        let shingles: Vec<u64> = (0..20).collect();
        temp.cache
            .put_api_shortcut_at(
                "https://a.test/p",
                "https://a.test/api",
                &shingles,
                500,
                true,
                now,
            )
            .unwrap();
        assert!(
            temp.cache
                .get_api_shortcut_at(
                    "https://a.test/p",
                    &shingles,
                    true,
                    now + API_SHORTCUT_TTL_SECS
                )
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn short_body_hash_requires_match_and_freshness() {
        let temp = TempCache::new("short");
        let now = now_secs();
        temp.cache
            .put_short_body_at("https://a.test/s", "abc123", true, now)
            .unwrap();
        assert!(
            temp.cache
                .is_short_body_at("https://a.test/s", "abc123", true, now + 10)
                .unwrap()
        );
        assert!(
            !temp
                .cache
                .is_short_body_at("https://a.test/s", "other", true, now + 10)
                .unwrap()
        );
        assert!(
            !temp
                .cache
                .is_short_body_at(
                    "https://a.test/s",
                    "abc123",
                    true,
                    now + SHORT_BODY_TTL_SECS
                )
                .unwrap()
        );
    }

    #[test]
    fn private_short_body_hash_never_leaks_to_public_callers() {
        let temp = TempCache::new("short-private");
        let now = now_secs();
        temp.cache
            .put_short_body_at("https://a.test/s", "abc123", false, now)
            .unwrap();
        assert!(
            !temp
                .cache
                .is_short_body_at("https://a.test/s", "abc123", true, now + 10)
                .unwrap(),
            "a public caller must not reuse a privately verified short body"
        );
        assert!(
            temp.cache
                .is_short_body_at("https://a.test/s", "abc123", false, now + 10)
                .unwrap()
        );
    }

    #[test]
    fn purge_and_clear_remove_rows() {
        let temp = TempCache::new("purge");
        let now = now_secs();
        temp.cache
            .put_page(&page("https://a.test/p", true, now))
            .unwrap();
        temp.cache
            .put_waf_cookie_at("a.test", "c=1", "ua", 10, true, now)
            .unwrap();
        temp.cache
            .put_short_body_at(
                "https://a.test/s",
                "hash",
                true,
                now - SHORT_BODY_TTL_SECS - 1,
            )
            .unwrap();
        assert!(temp.cache.purge_expired().unwrap() >= 1);
        // The page survives: page rows are evicted by TTL on read, not by purge.
        assert_eq!(temp.cache.page_count().unwrap(), 1);
        temp.cache.clear().unwrap();
        assert_eq!(temp.cache.page_count().unwrap(), 0);
    }

    #[test]
    fn migration_adds_public_only_to_legacy_tables() {
        let mut nonce = [0u8; 6];
        getrandom::fill(&mut nonce).expect("OS RNG unavailable");
        let name: String = nonce.iter().map(|byte| format!("{byte:02x}")).collect();
        let path =
            std::env::temp_dir().join(format!("rc-cache-legacy-{}-{name}.db", std::process::id()));
        // The pre-migration schema, with a row that predates the column.
        {
            let conn = Connection::open(&path).expect("open legacy");
            conn.execute_batch(
                "CREATE TABLE waf_cookies (host TEXT PRIMARY KEY, cookie_header TEXT NOT NULL,
                     user_agent TEXT NOT NULL, expires_at INTEGER NOT NULL);
                 CREATE TABLE host_identity (host TEXT PRIMARY KEY, identity TEXT NOT NULL,
                     learned_at INTEGER NOT NULL);
                 CREATE TABLE api_shortcuts (page_url TEXT PRIMARY KEY, api_url TEXT NOT NULL,
                     shingles_json TEXT NOT NULL, min_chars INTEGER NOT NULL, learned_at INTEGER NOT NULL);
                 CREATE TABLE short_body_hashes (url TEXT PRIMARY KEY, body_hash TEXT NOT NULL,
                     verified_at INTEGER NOT NULL);
                 INSERT INTO waf_cookies VALUES ('a.test', 'cf_clearance=old', 'ua', 9999999999);",
            )
            .expect("legacy schema");
        }
        let cache = Cache::open(&path).expect("migrate");
        let now = now_secs();
        assert!(
            cache
                .get_waf_cookie_at("a.test", true, now)
                .unwrap()
                .is_none(),
            "a legacy row has no public proof and must default to private"
        );
        assert!(
            cache
                .get_waf_cookie_at("a.test", false, now)
                .unwrap()
                .is_some()
        );
        // Opening twice must be idempotent.
        drop(cache);
        let reopened = Cache::open(&path).expect("reopen");
        assert!(
            reopened
                .get_waf_cookie_at("a.test", false, now)
                .unwrap()
                .is_some()
        );
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }
}
