pub mod acoustid;
pub mod coverart;
pub mod fingerprint;
pub mod musicbrainz;

use crate::model::{Credit, Idiom, ProvenanceSource, normalize_iso_date};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use thiserror::Error;

const USER_AGENT: &str = "clio/0.1.0 ( https://github.com/solforged/clio )";
const CACHE_TTL_OK_SECS: i64 = 30 * 86_400;
const CACHE_TTL_404_SECS: i64 = 7 * 86_400;

#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("http request failed for {url}: {message}")]
    Http { url: String, message: String },
    #[error("invalid response from {provider}: {message}")]
    Parse {
        provider: &'static str,
        message: String,
    },
    #[error("cache error: {0}")]
    Cache(String),
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

pub trait HttpTransport: Send + Sync {
    fn get(&self, url: &str) -> Result<HttpResponse, ProviderError>;
}

/// Extensibility seam for online catalog providers (`docs/design.md` §9).
pub trait MetadataProvider: Send + Sync {
    fn name(&self) -> &'static str;
    fn lookup_release(&self, id: &str) -> Result<Option<CatalogRelease>, ProviderError>;
    fn search_releases(
        &self,
        album: Option<&str>,
        artist: Option<&str>,
        track_count: Option<usize>,
    ) -> Result<Vec<String>, ProviderError>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogTrack {
    pub disc_number: u32,
    pub disc_total: u32,
    pub track_number: u32,
    pub track_total: u32,
    pub title: String,
    pub artist: String,
    pub artists: Vec<String>,
    pub mb_artist_ids: Vec<String>,
    pub length_ms: Option<u64>,
    pub mb_recording_id: Option<String>,
    pub mb_track_id: Option<String>,
    pub work: Option<String>,
    pub mb_work_id: Option<String>,
    pub work_composer: Option<String>,
    pub isrc: Option<String>,
    pub credits: Vec<Credit>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogRelease {
    pub mb_release_id: String,
    pub mb_release_group_id: Option<String>,
    pub title: String,
    pub album_artist: String,
    pub album_artists: Vec<String>,
    pub mb_album_artist_ids: Vec<String>,
    pub year: Option<i32>,
    #[serde(default)]
    pub release_date: Option<String>,
    pub original_year: Option<i32>,
    #[serde(default)]
    pub original_release_date: Option<String>,
    pub label: Option<String>,
    pub catalog_number: Option<String>,
    pub country: Option<String>,
    pub idiom_hint: Option<Idiom>,
    pub tracks: Vec<CatalogTrack>,
    pub source: ProvenanceSource,
}

impl CatalogRelease {
    pub fn effective_release_date(&self) -> Option<String> {
        self.release_date
            .as_deref()
            .and_then(normalize_iso_date)
            .or_else(|| self.year.map(|y| format!("{y:04}")))
    }

    pub fn effective_original_release_date(&self) -> Option<String> {
        self.original_release_date
            .as_deref()
            .and_then(normalize_iso_date)
            .or_else(|| self.original_year.map(|y| format!("{y:04}")))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverArt {
    pub bytes: Vec<u8>,
    pub mime_type: String,
}

impl CoverArt {
    pub fn extension(&self) -> &'static str {
        match self.mime_type.as_str() {
            "image/png" => "png",
            _ => "jpg",
        }
    }
}

/// Rate-limited HTTP client backed by a disposable local SQLite cache (`cache_dir/http.db`).
pub struct CachedHttpClient {
    agent: ureq::Agent,
    cache: Option<Mutex<Connection>>,
    last_hit: Mutex<HashMap<String, Instant>>,
}

impl CachedHttpClient {
    pub fn new(cache_dir: Option<&Path>) -> Result<Self, ProviderError> {
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(20)))
            .http_status_as_error(false)
            .user_agent(USER_AGENT)
            .build();
        let agent = ureq::Agent::new_with_config(config);

        let cache = match cache_dir {
            Some(dir) => Some(Mutex::new(open_http_cache(dir)?)),
            None => None,
        };

        Ok(Self {
            agent,
            cache,
            last_hit: Mutex::new(HashMap::new()),
        })
    }

    fn read_cache(&self, url: &str, now_secs: i64) -> Option<HttpResponse> {
        let guard = self.cache.as_ref()?.lock().ok()?;
        let row: Option<(i64, Option<String>, Vec<u8>, i64)> = guard
            .query_row(
                "SELECT status, content_type, body, fetched_at FROM http_cache WHERE url = ?1",
                [url],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .ok()?;
        let (status, content_type, body, fetched_at) = row?;
        let ttl = if status == 404 {
            CACHE_TTL_404_SECS
        } else {
            CACHE_TTL_OK_SECS
        };
        if now_secs.saturating_sub(fetched_at) > ttl {
            return None;
        }
        Some(HttpResponse {
            status: status as u16,
            content_type,
            body,
        })
    }

    fn write_cache(&self, url: &str, resp: &HttpResponse, now_secs: i64) {
        if resp.status != 200 && resp.status != 404 {
            return;
        }
        if let Some(cache) = &self.cache
            && let Ok(guard) = cache.lock()
        {
            let _ = guard.execute(
                "INSERT INTO http_cache (url, status, content_type, body, fetched_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(url) DO UPDATE SET
                    status = excluded.status,
                    content_type = excluded.content_type,
                    body = excluded.body,
                    fetched_at = excluded.fetched_at",
                params![
                    url,
                    i64::from(resp.status),
                    resp.content_type,
                    resp.body,
                    now_secs
                ],
            );
        }
    }

    fn wait_rate_limit(&self, url: &str) {
        let host = extract_host(url);
        let interval = match host {
            "musicbrainz.org" => Duration::from_millis(1050),
            "api.acoustid.org" => Duration::from_millis(350),
            "coverartarchive.org" => Duration::from_millis(250),
            _ => Duration::from_millis(200),
        };
        if let Ok(mut map) = self.last_hit.lock() {
            if let Some(prev) = map.get(host) {
                let elapsed = prev.elapsed();
                if elapsed < interval {
                    std::thread::sleep(interval - elapsed);
                }
            }
            map.insert(host.to_string(), Instant::now());
        }
    }
}

impl HttpTransport for CachedHttpClient {
    fn get(&self, url: &str) -> Result<HttpResponse, ProviderError> {
        let now = unix_now();
        if let Some(cached) = self.read_cache(url, now) {
            return Ok(cached);
        }

        self.wait_rate_limit(url);

        let mut resp = self
            .agent
            .get(url)
            .call()
            .map_err(|e| ProviderError::Http {
                url: url.to_string(),
                message: e.to_string(),
            })?;
        let status = resp.status().as_u16();
        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let body = resp
            .body_mut()
            .with_config()
            .limit(20 * 1024 * 1024)
            .read_to_vec()
            .map_err(|e| ProviderError::Http {
                url: url.to_string(),
                message: e.to_string(),
            })?;

        let out = HttpResponse {
            status,
            content_type,
            body,
        };
        self.write_cache(url, &out, now);
        Ok(out)
    }
}

fn open_http_cache(cache_dir: &Path) -> Result<Connection, ProviderError> {
    fs::create_dir_all(cache_dir).map_err(|e| ProviderError::Cache(e.to_string()))?;
    let path = cache_dir.join("http.db");
    let conn = Connection::open(&path).map_err(|e| ProviderError::Cache(e.to_string()))?;
    conn.pragma_update(None, "journal_mode", "WAL")
        .map_err(|e| ProviderError::Cache(e.to_string()))?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS http_cache (
            url TEXT PRIMARY KEY,
            status INTEGER NOT NULL,
            content_type TEXT,
            body BLOB NOT NULL,
            fetched_at INTEGER NOT NULL
        );",
    )
    .map_err(|e| ProviderError::Cache(e.to_string()))?;
    Ok(conn)
}

fn extract_host(url: &str) -> &str {
    let without_scheme = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    without_scheme.split(['/', '?', ':']).next().unwrap_or("")
}

pub(crate) fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
