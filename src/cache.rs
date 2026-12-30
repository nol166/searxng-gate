use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

pub type CacheResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Debug, Clone)]
pub struct CacheEntry {
    pub cache_key: String,
    pub raw_query: String,
    pub format: String,
    pub time_range: String,
    pub content_type: String,
    pub body: Vec<u8>,
    pub created_at: i64,
    pub expires_at: i64,
    pub last_hit_at: Option<i64>,
    pub hit_count: i64,
}

#[derive(Debug, Clone)]
pub struct SearchMatch {
    pub cache_key: String,
    pub raw_query: String,
    pub created_at: i64,
    pub hit_count: i64,
    pub titles: String,
    pub snippets: String,
    pub urls: String,
}

#[derive(Debug, Clone)]
pub struct CacheStats {
    pub entries: i64,
    pub hits: u64,
    pub misses: u64,
    pub stale_serves: u64,
    pub db_size_bytes: u64,
    pub oldest_entry_age_secs: Option<i64>,
}

/// SQLite is protected by a standard mutex. All cache methods are synchronous
/// and short; async handlers never hold this guard across an `.await`.
pub struct Cache {
    connection: Mutex<Connection>,
    path: PathBuf,
    hits: AtomicU64,
    misses: AtomicU64,
    stale_serves: AtomicU64,
}

impl Cache {
    pub fn open<P: AsRef<Path>>(path: P) -> CacheResult<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let connection = Connection::open(path)?;
        connection.busy_timeout(Duration::from_millis(5_000))?;
        connection.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            CREATE TABLE IF NOT EXISTS cache_entries (
                cache_key TEXT PRIMARY KEY,
                raw_query TEXT NOT NULL,
                format TEXT NOT NULL,
                time_range TEXT NOT NULL,
                content_type TEXT NOT NULL,
                body BLOB NOT NULL,
                created_at INTEGER NOT NULL,
                expires_at INTEGER NOT NULL,
                last_hit_at INTEGER,
                hit_count INTEGER NOT NULL DEFAULT 0
            );
            CREATE VIRTUAL TABLE IF NOT EXISTS search_fts USING fts5(
                cache_key UNINDEXED,
                query,
                titles,
                snippets,
                urls
            );
            ",
        )?;
        Ok(Self {
            connection: Mutex::new(connection),
            path: path.to_path_buf(),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            stale_serves: AtomicU64::new(0),
        })
    }

    /// Return an entry whether fresh or expired. A fresh lookup also records
    /// the hit in SQLite and in the running-instance counters.
    pub fn lookup(&self, cache_key: &str, now: i64) -> CacheResult<Option<CacheEntry>> {
        let connection = self
            .connection
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = connection
            .query_row(
                "SELECT cache_key, raw_query, format, time_range, content_type, body, \
                 created_at, expires_at, last_hit_at, hit_count \
                 FROM cache_entries WHERE cache_key = ?1",
                params![cache_key],
                |row| {
                    Ok(CacheEntry {
                        cache_key: row.get(0)?,
                        raw_query: row.get(1)?,
                        format: row.get(2)?,
                        time_range: row.get(3)?,
                        content_type: row.get(4)?,
                        body: row.get(5)?,
                        created_at: row.get(6)?,
                        expires_at: row.get(7)?,
                        last_hit_at: row.get(8)?,
                        hit_count: row.get(9)?,
                    })
                },
            )
            .optional()?;

        if let Some(entry) = entry.as_ref() {
            if now < entry.expires_at {
                connection.execute(
                    "UPDATE cache_entries SET last_hit_at = ?1, hit_count = hit_count + 1 \
                     WHERE cache_key = ?2",
                    params![now, cache_key],
                )?;
                self.hits.fetch_add(1, Ordering::Relaxed);
                let mut entry = entry.clone();
                entry.last_hit_at = Some(now);
                entry.hit_count += 1;
                return Ok(Some(entry));
            }
        }
        Ok(entry)
    }

    /// Insert or replace an entry and its FTS document, then prune the oldest
    /// entries if the configured bound has been exceeded.
    pub fn put(&self, entry: &CacheEntry, max_entries: usize) -> CacheResult<()> {
        let fts_document = if entry.format == "json" {
            Some(fts_document(&entry.body, &entry.raw_query))
        } else {
            None
        };
        let mut connection = self
            .connection
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let transaction = connection.transaction()?;
        transaction.execute(
            "INSERT INTO cache_entries \
             (cache_key, raw_query, format, time_range, content_type, body, created_at, \
              expires_at, last_hit_at, hit_count) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) \
             ON CONFLICT(cache_key) DO UPDATE SET \
                raw_query = excluded.raw_query, format = excluded.format, \
                time_range = excluded.time_range, content_type = excluded.content_type, \
                body = excluded.body, created_at = excluded.created_at, \
                expires_at = excluded.expires_at, last_hit_at = excluded.last_hit_at, \
                hit_count = excluded.hit_count",
            params![
                entry.cache_key,
                entry.raw_query,
                entry.format,
                entry.time_range,
                entry.content_type,
                entry.body.as_slice(),
                entry.created_at,
                entry.expires_at,
                entry.last_hit_at,
                entry.hit_count,
            ],
        )?;

        transaction.execute(
            "DELETE FROM search_fts WHERE cache_key = ?1",
            params![entry.cache_key],
        )?;
        if let Some((query, titles, snippets, urls)) = fts_document {
            transaction.execute(
                "INSERT INTO search_fts (cache_key, query, titles, snippets, urls) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![entry.cache_key, query, titles, snippets, urls],
            )?;
        }

        let count: i64 =
            transaction.query_row("SELECT COUNT(*) FROM cache_entries", [], |row| row.get(0))?;
        let max_entries = i64::try_from(max_entries).unwrap_or(i64::MAX);
        let excess = count - max_entries;
        let mut evicted_count = 0;
        if excess > 0 {
            let keys = {
                let mut statement = transaction.prepare(
                    "SELECT cache_key FROM cache_entries \
                     ORDER BY COALESCE(last_hit_at, created_at) ASC, cache_key ASC LIMIT ?1",
                )?;
                let rows = statement.query_map(params![excess], |row| row.get::<_, String>(0))?;
                rows.collect::<Result<Vec<_>, _>>()?
            };
            for key in keys {
                transaction.execute("DELETE FROM search_fts WHERE cache_key = ?1", params![key])?;
                evicted_count += transaction.execute(
                    "DELETE FROM cache_entries WHERE cache_key = ?1",
                    params![key],
                )?;
            }
        }
        transaction.commit()?;
        if evicted_count > 0 {
            tracing::info!(
                event = "EVICT",
                evicted = evicted_count,
                max_entries,
                "cache evicted"
            );
        }
        Ok(())
    }

    pub fn record_miss(&self) {
        self.misses.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_stale_serve(&self) {
        self.stale_serves.fetch_add(1, Ordering::Relaxed);
    }

    pub fn stats(&self, now: i64) -> CacheResult<CacheStats> {
        let connection = self
            .connection
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (entries, oldest_created): (i64, Option<i64>) = connection.query_row(
            "SELECT COUNT(*), MIN(created_at) FROM cache_entries",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        drop(connection);
        let db_size_bytes = fs::metadata(&self.path)
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        let oldest_entry_age_secs = if entries == 0 {
            None
        } else {
            Some(
                oldest_created
                    .map(|created| now.saturating_sub(created).max(0))
                    .unwrap_or(0),
            )
        };
        Ok(CacheStats {
            entries,
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            stale_serves: self.stale_serves.load(Ordering::Relaxed),
            db_size_bytes,
            oldest_entry_age_secs,
        })
    }

    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchMatch>, rusqlite::Error> {
        if query.trim().is_empty() {
            return Ok(Vec::new());
        }
        let connection = self
            .connection
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut statement = connection.prepare(
            "SELECT cache_entries.cache_key, cache_entries.raw_query, \
                    cache_entries.created_at, cache_entries.hit_count, \
                    search_fts.titles, search_fts.snippets, search_fts.urls \
             FROM search_fts \
             JOIN cache_entries ON cache_entries.cache_key = search_fts.cache_key \
             WHERE search_fts MATCH ?1 \
             ORDER BY cache_entries.created_at DESC LIMIT ?2",
        )?;
        let rows = statement.query_map(params![query, limit as i64], |row| {
            Ok(SearchMatch {
                cache_key: row.get(0)?,
                raw_query: row.get(1)?,
                created_at: row.get(2)?,
                hit_count: row.get(3)?,
                titles: row.get(4)?,
                snippets: row.get(5)?,
                urls: row.get(6)?,
            })
        })?;
        rows.collect()
    }
}

fn fts_document(body: &[u8], raw_query: &str) -> (String, String, String, String) {
    let parsed = serde_json::from_slice::<Value>(body).ok();
    let mut titles = Vec::new();
    let mut snippets = Vec::new();
    let mut urls = Vec::new();

    if let Some(value) = parsed.as_ref() {
        if let Some(results) = value.get("results").and_then(Value::as_array) {
            for result in results {
                if let Some(title) = result.get("title").and_then(Value::as_str) {
                    titles.push(title.to_string());
                }
                if let Some(url) = result.get("url").and_then(Value::as_str) {
                    urls.push(url.to_string());
                }
                if let Some(content) = result.get("content").and_then(Value::as_str) {
                    snippets.push(content.to_string());
                }
            }
        }
        if let Some(answers) = value.get("answers").and_then(Value::as_array) {
            for answer in answers {
                if let Some(text) = answer.as_str() {
                    snippets.push(text.to_string());
                } else if let Some(text) = answer
                    .get("answer")
                    .or_else(|| answer.get("content"))
                    .and_then(Value::as_str)
                {
                    snippets.push(text.to_string());
                }
            }
        }
    }

    (
        raw_query.to_string(),
        titles.join("\n"),
        snippets.join("\n"),
        urls.join("\n"),
    )
}
