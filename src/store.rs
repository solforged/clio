use crate::model::{
    AudioFormat, Credit, CreditRole, Idiom, Provenance, ProvenanceSource, ReleaseDetail,
    ReleaseRow, TrackDetail, TrackRow, fold_search_text,
};
use crate::player::queue::QueueEntry;
use crate::query::{Clause, FieldKey, FieldValue, Predicate, Query, YearFilter};
use regex::RegexBuilder;
use rusqlite::functions::FunctionFlags;
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

const SCHEMA_V1: &str = include_str!("../migrations/0001_init.sql");
const SCHEMA_V2: &str = include_str!("../migrations/0002_undo_journal.sql");
const SCHEMA_V3: &str = include_str!("../migrations/0003_review_queue.sql");
const SCHEMA_V4: &str = include_str!("../migrations/0004_playback.sql");

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("failed to create database directory: {0}")]
    CreateDir(#[source] std::io::Error),
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("invalid regex `{pattern}`: {source}")]
    InvalidRegex {
        pattern: String,
        #[source]
        source: regex::Error,
    },
    #[error("invalid added time filter: {0}")]
    InvalidAddedFilter(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingFile {
    pub id: i64,
    pub rel_path: String,
    pub size_bytes: u64,
    pub mtime_secs: i64,
    pub head_hash: String,
    pub missing: bool,
}

#[derive(Debug, Clone)]
pub struct ScannedTrack {
    pub rel_path: String,
    pub dir_hint: String,
    pub size_bytes: u64,
    pub mtime_secs: i64,
    pub head_hash: String,
    pub title: String,
    pub artist: String,
    pub album_artist: String,
    pub album: String,
    pub genre: Option<String>,
    pub disc_number: Option<u32>,
    pub disc_total: Option<u32>,
    pub track_number: Option<u32>,
    pub track_total: Option<u32>,
    pub work: Option<String>,
    pub work_composer: Option<String>,
    pub mb_work_id: Option<String>,
    pub movement: Option<String>,
    pub movement_number: Option<u32>,
    pub year: Option<i32>,
    pub release_date: Option<String>,
    pub original_year: Option<i32>,
    pub original_release_date: Option<String>,
    pub idiom: Idiom,
    pub label: Option<String>,
    pub catalog_number: Option<String>,
    pub length_ms: u64,
    pub format: AudioFormat,
    pub lossless: bool,
    pub sample_rate: Option<u32>,
    pub bit_depth: Option<u8>,
    pub channels: Option<u8>,
    pub bitrate_kbps: Option<u32>,
    pub isrc: Option<String>,
    pub mb_recording_id: Option<String>,
    pub mb_track_id: Option<String>,
    pub mb_release_id: Option<String>,
    pub mb_release_group_id: Option<String>,
    pub acoustid_id: Option<String>,
    pub art_path: Option<String>,
    pub credits: Vec<Credit>,
    pub inferred_release_attrs: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub struct MovedFile {
    pub track_id: i64,
    pub new_rel_path: String,
    pub mtime_secs: i64,
}

#[derive(Debug, Default)]
pub struct ScanBatch {
    pub upserts: Vec<ScannedTrack>,
    pub moves: Vec<MovedFile>,
    pub mark_missing_ids: Vec<i64>,
    pub restored_ids: Vec<i64>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ScanApplyCounts {
    pub added: usize,
    pub updated: usize,
    pub moved: usize,
    pub marked_missing: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortBy {
    #[default]
    Library,
    Title,
    Artist,
    Album,
    Year,
    Length,
    Added,
    Path,
}

#[derive(Debug, Clone, Default)]
pub struct ListOptions {
    pub sort: SortBy,
    pub desc: bool,
    pub limit: Option<usize>,
    pub include_missing: bool,
    pub only_missing: bool,
    pub approx_threshold: f64,
}

/// What a query matches in total, however many rows a list shows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub releases: usize,
    pub tracks: usize,
    pub length_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoBatchInfo {
    pub id: i64,
    pub kind: String,
    pub summary: String,
    pub created_at: i64,
    pub undone_at: Option<i64>,
    pub op_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoOpRecord {
    pub seq: i64,
    pub op_kind: String,
    pub payload_json: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewRow {
    pub id: i64,
    pub source_dir: String,
    pub status: String,
    pub reason: String,
    pub best_score: Option<f64>,
    pub payload_json: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersistedPlaybackState {
    pub queue_json: String,
    pub cursor: Option<usize>,
    pub position_ms: u64,
    pub volume: f64,
    pub repeat_mode: String,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListenRecord {
    pub track_id: Option<i64>,
    pub rel_path: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub started_at: i64,
    pub played_ms: u64,
    pub completed: bool,
}

pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(StoreError::CreateDir)?;
        }
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self, StoreError> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        register_functions(&conn)?;

        let version: i32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version < 1 {
            conn.execute_batch(SCHEMA_V1)?;
            conn.pragma_update(None, "user_version", 1)?;
        }
        if version < 2 {
            conn.execute_batch(SCHEMA_V2)?;
            conn.pragma_update(None, "user_version", 2)?;
        }
        if version < 3 {
            conn.execute_batch(SCHEMA_V3)?;
            conn.pragma_update(None, "user_version", 3)?;
        }
        if version < 4 {
            conn.execute_batch(SCHEMA_V4)?;
            conn.pragma_update(None, "user_version", 4)?;
        }

        Ok(Self { conn })
    }

    pub fn existing_files(&self) -> Result<HashMap<String, ExistingFile>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, rel_path, size_bytes, mtime_secs, head_hash, missing FROM tracks",
        )?;
        let rows = stmt.query_map([], |row| {
            let size: i64 = row.get(2)?;
            let missing: i64 = row.get(5)?;
            Ok(ExistingFile {
                id: row.get(0)?,
                rel_path: row.get(1)?,
                size_bytes: size.max(0) as u64,
                mtime_secs: row.get(3)?,
                head_hash: row.get(4)?,
                missing: missing != 0,
            })
        })?;
        let mut out = HashMap::new();
        for row in rows {
            let file = row?;
            out.insert(file.rel_path.clone(), file);
        }
        Ok(out)
    }

    pub fn apply_scan_batch(
        &mut self,
        batch: &ScanBatch,
        now_secs: i64,
    ) -> Result<ScanApplyCounts, StoreError> {
        let tx = self.conn.transaction()?;
        let mut counts = ScanApplyCounts::default();

        for mv in &batch.moves {
            tx.execute(
                "UPDATE tracks SET rel_path = ?1, mtime_secs = ?2, missing = 0, updated_at = ?3 WHERE id = ?4",
                params![mv.new_rel_path, mv.mtime_secs, now_secs, mv.track_id],
            )?;
            counts.moved += 1;
        }

        for &id in &batch.restored_ids {
            tx.execute(
                "UPDATE tracks SET missing = 0, updated_at = ?1 WHERE id = ?2",
                params![now_secs, id],
            )?;
        }

        for track in &batch.upserts {
            let inserted = upsert_scanned_track(&tx, track, now_secs)?;
            if inserted {
                counts.added += 1;
            } else {
                counts.updated += 1;
            }
        }

        for &id in &batch.mark_missing_ids {
            let changed = tx.execute(
                "UPDATE tracks SET missing = 1, updated_at = ?1 WHERE id = ?2 AND missing = 0",
                params![now_secs, id],
            )?;
            counts.marked_missing += changed;
        }

        tx.commit()?;
        Ok(counts)
    }

    pub fn set_track_attr(&self, track_id: i64, key: &str, value: &str) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO track_attrs (track_id, key, value, value_folded)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(track_id, key) DO UPDATE SET value = excluded.value, value_folded = excluded.value_folded",
            params![track_id, key.to_ascii_lowercase(), value, fold_search_text(value)],
        )?;
        Ok(())
    }

    pub fn get_track_attr(&self, track_id: i64, key: &str) -> Result<Option<String>, StoreError> {
        self.conn
            .query_row(
                "SELECT value FROM track_attrs WHERE track_id = ?1 AND key = ?2",
                params![track_id, key.to_ascii_lowercase()],
                |row| row.get(0),
            )
            .optional()
            .map_err(StoreError::from)
    }

    pub fn delete_track_attr(&self, track_id: i64, key: &str) -> Result<(), StoreError> {
        self.conn.execute(
            "DELETE FROM track_attrs WHERE track_id = ?1 AND key = ?2",
            params![track_id, key.to_ascii_lowercase()],
        )?;
        Ok(())
    }

    pub fn set_release_attr(
        &self,
        release_id: i64,
        key: &str,
        value: &str,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO release_attrs (release_id, key, value, value_folded)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(release_id, key) DO UPDATE SET value = excluded.value, value_folded = excluded.value_folded",
            params![release_id, key.to_ascii_lowercase(), value, fold_search_text(value)],
        )?;
        Ok(())
    }

    pub fn get_release_attr(
        &self,
        release_id: i64,
        key: &str,
    ) -> Result<Option<String>, StoreError> {
        self.conn
            .query_row(
                "SELECT value FROM release_attrs WHERE release_id = ?1 AND key = ?2",
                params![release_id, key.to_ascii_lowercase()],
                |row| row.get(0),
            )
            .optional()
            .map_err(StoreError::from)
    }

    pub fn delete_release_attr(&self, release_id: i64, key: &str) -> Result<(), StoreError> {
        self.conn.execute(
            "DELETE FROM release_attrs WHERE release_id = ?1 AND key = ?2",
            params![release_id, key.to_ascii_lowercase()],
        )?;
        Ok(())
    }

    pub fn update_track_path(
        &mut self,
        track_id: i64,
        new_rel_path: &str,
        mtime_secs: i64,
        now_secs: i64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE tracks SET rel_path = ?1, mtime_secs = ?2, missing = 0, updated_at = ?3 WHERE id = ?4",
            params![new_rel_path, mtime_secs, now_secs, track_id],
        )?;
        Ok(())
    }

    pub fn update_release_art_path(
        &mut self,
        release_id: i64,
        art_path: Option<&str>,
        now_secs: i64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE releases SET art_path = ?1, updated_at = ?2 WHERE id = ?3",
            params![art_path, now_secs, release_id],
        )?;
        Ok(())
    }

    /// Updates an already-indexed track in place after `retag` or tag `undo`, keeping its
    /// existing `release_id` (unless album/album_artist changed) and never injecting new
    /// path-inferred attributes.
    pub fn refresh_retagged_track(
        &mut self,
        track_id: i64,
        track: &ScannedTrack,
        now_secs: i64,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        let (existing_release_id, existing_album, existing_album_artist): (i64, String, String) =
            tx.query_row(
                "SELECT t.release_id, r.title, r.album_artist
                 FROM tracks t JOIN releases r ON r.id = t.release_id
                 WHERE t.id = ?1",
                [track_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;

        let release_id =
            if existing_album == track.album && existing_album_artist == track.album_artist {
                let label_folded = track.label.as_deref().map(fold_search_text);
                tx.execute(
                    "UPDATE releases SET
                    year = ?1,
                    original_year = COALESCE(?2, original_year),
                    label = ?3,
                    label_folded = ?4,
                    catalog_number = ?5,
                    updated_at = ?6
                 WHERE id = ?7",
                    params![
                        track.year,
                        track.original_year,
                        track.label,
                        label_folded,
                        track.catalog_number,
                        now_secs,
                        existing_release_id,
                    ],
                )?;
                existing_release_id
            } else {
                upsert_release(&tx, track, now_secs)?
            };

        let work_id = match &track.work {
            Some(work_title) => Some(upsert_work(
                &tx,
                work_title,
                track.work_composer.as_deref(),
                track.mb_work_id.as_deref(),
            )?),
            None => None,
        };

        let title_folded = fold_search_text(&track.title);
        let artist_folded = fold_search_text(&track.artist);
        let album_artist_folded = fold_search_text(&track.album_artist);
        let album_folded = fold_search_text(&track.album);
        let genre_folded = track.genre.as_deref().map(fold_search_text);
        let movement_folded = track.movement.as_deref().map(fold_search_text);

        tx.execute(
            "UPDATE tracks SET
                release_id = ?1, work_id = ?2, size_bytes = ?3, mtime_secs = ?4, head_hash = ?5,
                title = ?6, title_folded = ?7, artist = ?8, artist_folded = ?9,
                album_artist = ?10, album_artist_folded = ?11, album = ?12, album_folded = ?13,
                genre = ?14, genre_folded = ?15, disc_number = ?16, disc_total = ?17,
                track_number = ?18, track_total = ?19, movement = ?20, movement_folded = ?21,
                movement_number = ?22, year = ?23, isrc = ?24, updated_at = ?25
             WHERE id = ?26",
            params![
                release_id,
                work_id,
                track.size_bytes as i64,
                track.mtime_secs,
                track.head_hash,
                track.title,
                title_folded,
                track.artist,
                artist_folded,
                track.album_artist,
                album_artist_folded,
                track.album,
                album_folded,
                track.genre,
                genre_folded,
                track.disc_number.map(i64::from),
                track.disc_total.map(i64::from),
                track.track_number.map(i64::from),
                track.track_total.map(i64::from),
                track.movement,
                movement_folded,
                track.movement_number.map(i64::from),
                track.year,
                track.isrc,
                now_secs,
                track_id,
            ],
        )?;

        tx.execute(
            "UPDATE releases SET
                year = (SELECT MIN(year) FROM tracks WHERE release_id = releases.id AND missing = 0),
                updated_at = ?1
             WHERE id = ?2",
            params![now_secs, release_id],
        )?;

        replace_track_credits_and_fts(
            &tx,
            track_id,
            track,
            &title_folded,
            &artist_folded,
            &album_artist_folded,
            &album_folded,
            genre_folded.as_deref(),
            movement_folded.as_deref(),
        )?;

        tx.commit()?;
        Ok(())
    }

    pub fn record_undo_batch(
        &mut self,
        kind: &str,
        summary: &str,
        ops: &[(String, String)],
        now_secs: i64,
    ) -> Result<i64, StoreError> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO undo_batches (kind, summary, created_at) VALUES (?1, ?2, ?3)",
            params![kind, summary, now_secs],
        )?;
        let batch_id = tx.last_insert_rowid();
        for (idx, (op_kind, payload_json)) in ops.iter().enumerate() {
            tx.execute(
                "INSERT INTO undo_ops (batch_id, seq, op_kind, payload_json) VALUES (?1, ?2, ?3, ?4)",
                params![batch_id, idx as i64, op_kind, payload_json],
            )?;
        }
        tx.commit()?;
        Ok(batch_id)
    }

    pub fn list_undo_batches(&self, limit: usize) -> Result<Vec<UndoBatchInfo>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT b.id, b.kind, b.summary, b.created_at, b.undone_at,
                    (SELECT COUNT(*) FROM undo_ops o WHERE o.batch_id = b.id) AS op_count
             FROM undo_batches b
             ORDER BY b.id DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit as i64], |row| {
            let count: i64 = row.get(5)?;
            Ok(UndoBatchInfo {
                id: row.get(0)?,
                kind: row.get(1)?,
                summary: row.get(2)?,
                created_at: row.get(3)?,
                undone_at: row.get(4)?,
                op_count: count.max(0) as usize,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn load_undo_batch(
        &self,
        batch_id: Option<i64>,
    ) -> Result<Option<(UndoBatchInfo, Vec<UndoOpRecord>)>, StoreError> {
        let info = match batch_id {
            Some(id) => self
                .conn
                .query_row(
                    "SELECT b.id, b.kind, b.summary, b.created_at, b.undone_at,
                            (SELECT COUNT(*) FROM undo_ops o WHERE o.batch_id = b.id) AS op_count
                     FROM undo_batches b WHERE b.id = ?1",
                    [id],
                    |row| {
                        let count: i64 = row.get(5)?;
                        Ok(UndoBatchInfo {
                            id: row.get(0)?,
                            kind: row.get(1)?,
                            summary: row.get(2)?,
                            created_at: row.get(3)?,
                            undone_at: row.get(4)?,
                            op_count: count.max(0) as usize,
                        })
                    },
                )
                .optional()?,
            None => self
                .conn
                .query_row(
                    "SELECT b.id, b.kind, b.summary, b.created_at, b.undone_at,
                            (SELECT COUNT(*) FROM undo_ops o WHERE o.batch_id = b.id) AS op_count
                     FROM undo_batches b
                     WHERE b.undone_at IS NULL
                     ORDER BY b.id DESC
                     LIMIT 1",
                    [],
                    |row| {
                        let count: i64 = row.get(5)?;
                        Ok(UndoBatchInfo {
                            id: row.get(0)?,
                            kind: row.get(1)?,
                            summary: row.get(2)?,
                            created_at: row.get(3)?,
                            undone_at: row.get(4)?,
                            op_count: count.max(0) as usize,
                        })
                    },
                )
                .optional()?,
        };

        let Some(info) = info else {
            return Ok(None);
        };

        let mut stmt = self.conn.prepare(
            "SELECT seq, op_kind, payload_json FROM undo_ops WHERE batch_id = ?1 ORDER BY seq DESC",
        )?;
        let rows = stmt.query_map([info.id], |row| {
            Ok(UndoOpRecord {
                seq: row.get(0)?,
                op_kind: row.get(1)?,
                payload_json: row.get(2)?,
            })
        })?;
        let mut ops = Vec::new();
        for row in rows {
            ops.push(row?);
        }
        Ok(Some((info, ops)))
    }

    pub fn mark_undo_batch_undone(
        &mut self,
        batch_id: i64,
        now_secs: i64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE undo_batches SET undone_at = ?1 WHERE id = ?2",
            params![now_secs, batch_id],
        )?;
        Ok(())
    }

    pub fn upsert_imported_track(
        &mut self,
        track: &ScannedTrack,
        provenance_source: ProvenanceSource,
        provenance_confidence: Option<f64>,
        now_secs: i64,
    ) -> Result<(i64, i64), StoreError> {
        let tx = self.conn.transaction()?;
        upsert_scanned_track(&tx, track, now_secs)?;
        let (track_id, release_id): (i64, i64) = tx.query_row(
            "SELECT id, release_id FROM tracks WHERE rel_path = ?1",
            [&track.rel_path],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        tx.execute(
            "UPDATE tracks SET provenance_source = ?1, provenance_confidence = ?2, updated_at = ?3 WHERE id = ?4",
            params![
                provenance_source.as_str(),
                provenance_confidence,
                now_secs,
                track_id
            ],
        )?;
        tx.execute(
            "UPDATE releases SET provenance_source = ?1, provenance_confidence = ?2, updated_at = ?3 WHERE id = ?4",
            params![
                provenance_source.as_str(),
                provenance_confidence,
                now_secs,
                release_id
            ],
        )?;
        tx.commit()?;
        Ok((track_id, release_id))
    }

    pub fn delete_track_and_prune_empty(&mut self, track_id: i64) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        let ids: Option<(i64, Option<i64>)> = tx
            .query_row(
                "SELECT release_id, work_id FROM tracks WHERE id = ?1",
                [track_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        tx.execute("DELETE FROM tracks_fts WHERE rowid = ?1", [track_id])?;
        tx.execute("DELETE FROM tracks WHERE id = ?1", [track_id])?;
        if let Some((release_id, work_id)) = ids {
            let remaining: i64 = tx.query_row(
                "SELECT COUNT(*) FROM tracks WHERE release_id = ?1",
                [release_id],
                |row| row.get(0),
            )?;
            if remaining == 0 {
                tx.execute("DELETE FROM releases WHERE id = ?1", [release_id])?;
            }
            if let Some(wid) = work_id {
                let w_remaining: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM tracks WHERE work_id = ?1",
                    [wid],
                    |row| row.get(0),
                )?;
                if w_remaining == 0 {
                    tx.execute("DELETE FROM works WHERE id = ?1", [wid])?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn enqueue_review(
        &mut self,
        source_dir: &str,
        reason: &str,
        best_score: Option<f64>,
        payload_json: &str,
        now_secs: i64,
    ) -> Result<i64, StoreError> {
        let existing: Option<i64> = self
            .conn
            .query_row(
                "SELECT id FROM review_queue WHERE source_dir = ?1 AND status = 'pending'",
                [source_dir],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(id) = existing {
            self.conn.execute(
                "UPDATE review_queue SET reason = ?1, best_score = ?2, payload_json = ?3, updated_at = ?4 WHERE id = ?5",
                params![reason, best_score, payload_json, now_secs, id],
            )?;
            return Ok(id);
        }
        self.conn.execute(
            "INSERT INTO review_queue (source_dir, status, reason, best_score, payload_json, created_at, updated_at)
             VALUES (?1, 'pending', ?2, ?3, ?4, ?5, ?5)",
            params![source_dir, reason, best_score, payload_json, now_secs],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn list_review_items(&self, status: Option<&str>) -> Result<Vec<ReviewRow>, StoreError> {
        let sql = match status {
            Some(_) => {
                "SELECT id, source_dir, status, reason, best_score, payload_json, created_at, updated_at
                 FROM review_queue WHERE status = ?1 ORDER BY id ASC"
            }
            None => {
                "SELECT id, source_dir, status, reason, best_score, payload_json, created_at, updated_at
                 FROM review_queue ORDER BY id ASC"
            }
        };
        let mut stmt = self.conn.prepare(sql)?;
        let mapper = |row: &rusqlite::Row<'_>| {
            Ok(ReviewRow {
                id: row.get(0)?,
                source_dir: row.get(1)?,
                status: row.get(2)?,
                reason: row.get(3)?,
                best_score: row.get(4)?,
                payload_json: row.get(5)?,
                created_at: row.get(6)?,
                updated_at: row.get(7)?,
            })
        };
        let mut out = Vec::new();
        if let Some(st) = status {
            for r in stmt.query_map([st], mapper)? {
                out.push(r?);
            }
        } else {
            for r in stmt.query_map([], mapper)? {
                out.push(r?);
            }
        }
        Ok(out)
    }

    pub fn load_review_item(&self, id: i64) -> Result<Option<ReviewRow>, StoreError> {
        self.conn
            .query_row(
                "SELECT id, source_dir, status, reason, best_score, payload_json, created_at, updated_at
                 FROM review_queue WHERE id = ?1",
                [id],
                |row| {
                    Ok(ReviewRow {
                        id: row.get(0)?,
                        source_dir: row.get(1)?,
                        status: row.get(2)?,
                        reason: row.get(3)?,
                        best_score: row.get(4)?,
                        payload_json: row.get(5)?,
                        created_at: row.get(6)?,
                        updated_at: row.get(7)?,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    pub fn update_review_status(
        &mut self,
        id: i64,
        status: &str,
        now_secs: i64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE review_queue SET status = ?1, updated_at = ?2 WHERE id = ?3",
            params![status, now_secs, id],
        )?;
        Ok(())
    }

    pub fn update_review_payload(
        &mut self,
        id: i64,
        reason: &str,
        best_score: Option<f64>,
        payload_json: &str,
        now_secs: i64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE review_queue SET reason = ?1, best_score = ?2, payload_json = ?3, updated_at = ?4 WHERE id = ?5",
            params![reason, best_score, payload_json, now_secs, id],
        )?;
        Ok(())
    }

    pub fn save_playback_state(
        &mut self,
        state: &PersistedPlaybackState,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO playback_state (id, queue_json, cursor, position_ms, volume, repeat_mode, updated_at)
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET
                queue_json = excluded.queue_json,
                cursor = excluded.cursor,
                position_ms = excluded.position_ms,
                volume = excluded.volume,
                repeat_mode = excluded.repeat_mode,
                updated_at = excluded.updated_at",
            params![
                state.queue_json,
                state.cursor.map(|c| c as i64),
                state.position_ms as i64,
                state.volume,
                state.repeat_mode,
                state.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn load_playback_state(&self) -> Result<Option<PersistedPlaybackState>, StoreError> {
        self.conn
            .query_row(
                "SELECT queue_json, cursor, position_ms, volume, repeat_mode, updated_at
                 FROM playback_state WHERE id = 1",
                [],
                |row| {
                    let pos: i64 = row.get(2)?;
                    Ok(PersistedPlaybackState {
                        queue_json: row.get(0)?,
                        cursor: row.get::<_, Option<i64>>(1)?.map(|v| v.max(0) as usize),
                        position_ms: pos.max(0) as u64,
                        volume: row.get(3)?,
                        repeat_mode: row.get(4)?,
                        updated_at: row.get(5)?,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    pub fn record_listen(&mut self, listen: &ListenRecord) -> Result<i64, StoreError> {
        self.conn.execute(
            "INSERT INTO listens (track_id, rel_path, title, artist, album, started_at, played_ms, completed)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                listen.track_id,
                listen.rel_path,
                listen.title,
                listen.artist,
                listen.album,
                listen.started_at,
                listen.played_ms as i64,
                i64::from(listen.completed),
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn recent_listens(&self, limit: usize) -> Result<Vec<ListenRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT track_id, rel_path, title, artist, album, started_at, played_ms, completed
             FROM listens ORDER BY started_at DESC, id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit as i64], |row| {
            let played: i64 = row.get(6)?;
            let comp: i64 = row.get(7)?;
            Ok(ListenRecord {
                track_id: row.get(0)?,
                rel_path: row.get(1)?,
                title: row.get(2)?,
                artist: row.get(3)?,
                album: row.get(4)?,
                started_at: row.get(5)?,
                played_ms: played.max(0) as u64,
                completed: comp != 0,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn query_queue_entries(
        &self,
        query: &Query,
        opts: &ListOptions,
    ) -> Result<Vec<QueueEntry>, StoreError> {
        let now = unix_now_secs();
        let (where_sql, params) = build_where(query, opts, now)?;
        let order_sql = track_order_sql(opts.sort, opts.desc);
        let limit_sql = opts
            .limit
            .map(|n| format!(" LIMIT {n}"))
            .unwrap_or_default();

        let sql = format!(
            "SELECT t.id, t.release_id, t.work_id, t.rel_path, t.title, t.artist,
                    t.album_artist, t.album, r.idiom, t.disc_number, t.track_number,
                    t.length_ms, t.format, r.art_path
             FROM tracks t
             JOIN releases r ON r.id = t.release_id
             LEFT JOIN works w ON w.id = t.work_id
             {where_sql}
             ORDER BY {order_sql}{limit_sql}"
        );

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params.iter()), map_queue_entry_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn queue_entries_for_release(
        &self,
        release_id: i64,
    ) -> Result<Vec<QueueEntry>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT t.id, t.release_id, t.work_id, t.rel_path, t.title, t.artist,
                    t.album_artist, t.album, r.idiom, t.disc_number, t.track_number,
                    t.length_ms, t.format, r.art_path
             FROM tracks t
             JOIN releases r ON r.id = t.release_id
             WHERE t.release_id = ?1 AND t.missing = 0
             ORDER BY COALESCE(t.disc_number, 1), COALESCE(t.track_number, 999999), t.id",
        )?;
        let rows = stmt.query_map([release_id], map_queue_entry_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn queue_entry_for_track(&self, track_id: i64) -> Result<Option<QueueEntry>, StoreError> {
        self.conn
            .query_row(
                "SELECT t.id, t.release_id, t.work_id, t.rel_path, t.title, t.artist,
                        t.album_artist, t.album, r.idiom, t.disc_number, t.track_number,
                        t.length_ms, t.format, r.art_path
                 FROM tracks t
                 JOIN releases r ON r.id = t.release_id
                 WHERE t.id = ?1 AND t.missing = 0",
                [track_id],
                map_queue_entry_row,
            )
            .optional()
            .map_err(StoreError::from)
    }

    pub fn load_all_present_releases(&self) -> Result<Vec<ReleaseDetail>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT r.id FROM releases r
             JOIN tracks t ON t.release_id = r.id
             WHERE t.missing = 0
             ORDER BY r.id",
        )?;
        let ids: Vec<i64> = stmt
            .query_map([], |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(detail) = self.load_release_detail(id, false)? {
                out.push(detail);
            }
        }
        Ok(out)
    }

    pub fn load_track_detail(&self, track_id: i64) -> Result<Option<TrackDetail>, StoreError> {
        let track = self
            .conn
            .query_row(
                "SELECT t.id, t.release_id, t.rel_path, t.size_bytes, t.head_hash, t.title, t.artist,
                        t.album_artist, t.album, t.genre, t.disc_number, t.disc_total,
                        t.track_number, t.track_total, w.title, t.movement, t.movement_number,
                        COALESCE(t.year, r.year), t.length_ms, t.format, t.lossless,
                        t.sample_rate, t.bit_depth, t.channels, t.bitrate_kbps,
                        t.isrc, t.mb_recording_id, t.mb_track_id, t.acoustid_id,
                        t.provenance_source, t.provenance_confidence, t.missing
                 FROM tracks t
                 JOIN releases r ON r.id = t.release_id
                 LEFT JOIN works w ON w.id = t.work_id
                 WHERE t.id = ?1",
                [track_id],
                |row| {
                    let size: i64 = row.get(3)?;
                    let length_ms: i64 = row.get(18)?;
                    let lossless: i64 = row.get(20)?;
                    let prov_raw: String = row.get(29)?;
                    let missing: i64 = row.get(31)?;
                    Ok(TrackDetail {
                        id: row.get(0)?,
                        release_id: row.get(1)?,
                        rel_path: row.get(2)?,
                        size_bytes: size.max(0) as u64,
                        head_hash: row.get(4)?,
                        title: row.get(5)?,
                        artist: row.get(6)?,
                        album_artist: row.get(7)?,
                        album: row.get(8)?,
                        genre: row.get(9)?,
                        disc_number: row.get::<_, Option<i64>>(10)?.map(|v| v as u32),
                        disc_total: row.get::<_, Option<i64>>(11)?.map(|v| v as u32),
                        track_number: row.get::<_, Option<i64>>(12)?.map(|v| v as u32),
                        track_total: row.get::<_, Option<i64>>(13)?.map(|v| v as u32),
                        work: row.get(14)?,
                        movement: row.get(15)?,
                        movement_number: row.get::<_, Option<i64>>(16)?.map(|v| v as u32),
                        year: row.get(17)?,
                        length_ms: length_ms.max(0) as u64,
                        format: row.get(19)?,
                        lossless: lossless != 0,
                        sample_rate: row.get::<_, Option<i64>>(21)?.map(|v| v as u32),
                        bit_depth: row.get::<_, Option<i64>>(22)?.map(|v| v as u8),
                        channels: row.get::<_, Option<i64>>(23)?.map(|v| v as u8),
                        bitrate_kbps: row.get::<_, Option<i64>>(24)?.map(|v| v as u32),
                        isrc: row.get(25)?,
                        mb_recording_id: row.get(26)?,
                        mb_track_id: row.get(27)?,
                        acoustid_id: row.get(28)?,
                        provenance: Provenance {
                            source: prov_raw.parse().unwrap_or(ProvenanceSource::Local),
                            confidence: row.get(30)?,
                        },
                        missing: missing != 0,
                        credits: Vec::new(),
                        attrs: BTreeMap::new(),
                    })
                },
            )
            .optional()?;
        let Some(mut track) = track else {
            return Ok(None);
        };
        track.credits = self.load_track_credits(track.id)?;
        track.attrs = self.load_track_attrs(track.id)?;
        Ok(Some(track))
    }

    pub fn query_tracks(
        &self,
        query: &Query,
        opts: &ListOptions,
    ) -> Result<Vec<TrackRow>, StoreError> {
        let now = unix_now_secs();
        let (where_sql, params) = build_where(query, opts, now)?;
        let order_sql = track_order_sql(opts.sort, opts.desc);
        let limit_sql = opts
            .limit
            .map(|n| format!(" LIMIT {n}"))
            .unwrap_or_default();

        let sql = format!(
            "SELECT t.id, t.release_id, t.rel_path, t.title, t.artist, t.album_artist, t.album,
                    t.disc_number, t.track_number, COALESCE(t.year, r.year), t.length_ms,
                    t.format, t.lossless, r.idiom, t.missing
             FROM tracks t
             JOIN releases r ON r.id = t.release_id
             LEFT JOIN works w ON w.id = t.work_id
             {where_sql}
             ORDER BY {order_sql}{limit_sql}"
        );

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params.iter()), |row| {
            let idiom_raw: String = row.get(13)?;
            let length_ms: i64 = row.get(10)?;
            let lossless: i64 = row.get(12)?;
            let missing: i64 = row.get(14)?;
            Ok(TrackRow {
                id: row.get(0)?,
                release_id: row.get(1)?,
                rel_path: row.get(2)?,
                title: row.get(3)?,
                artist: row.get(4)?,
                album_artist: row.get(5)?,
                album: row.get(6)?,
                disc_number: row.get::<_, Option<i64>>(7)?.map(|v| v as u32),
                track_number: row.get::<_, Option<i64>>(8)?.map(|v| v as u32),
                year: row.get(9)?,
                length_ms: length_ms.max(0) as u64,
                format: row.get(11)?,
                lossless: lossless != 0,
                idiom: idiom_raw.parse().unwrap_or(Idiom::Album),
                missing: missing != 0,
            })
        })?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// The release count, track count and total length of everything `query` matches. The sort and
    /// limit of `opts` do not apply; its missing-track flags do.
    pub fn count_matches(&self, query: &Query, opts: &ListOptions) -> Result<Counts, StoreError> {
        let now = unix_now_secs();
        let (where_sql, params) = build_where(query, opts, now)?;
        let sql = format!(
            "SELECT COUNT(DISTINCT r.id), COUNT(*), COALESCE(SUM(t.length_ms), 0)
             FROM tracks t
             JOIN releases r ON r.id = t.release_id
             LEFT JOIN works w ON w.id = t.work_id
             {where_sql}"
        );
        self.conn
            .query_row(&sql, params_from_iter(params.iter()), |row| {
                let releases: i64 = row.get(0)?;
                let tracks: i64 = row.get(1)?;
                let length_ms: i64 = row.get(2)?;
                Ok(Counts {
                    releases: releases.max(0) as usize,
                    tracks: tracks.max(0) as usize,
                    length_ms: length_ms.max(0) as u64,
                })
            })
            .map_err(StoreError::from)
    }

    pub fn query_releases(
        &self,
        query: &Query,
        opts: &ListOptions,
    ) -> Result<Vec<ReleaseRow>, StoreError> {
        let now = unix_now_secs();
        let (where_sql, params) = build_where(query, opts, now)?;
        let order_sql = release_order_sql(opts.sort, opts.desc);
        let limit_sql = opts
            .limit
            .map(|n| format!(" LIMIT {n}"))
            .unwrap_or_default();

        let sql = format!(
            "SELECT r.id, r.title, r.album_artist, r.year, r.idiom,
                    COUNT(t.id) AS track_count,
                    COALESCE(SUM(t.length_ms), 0) AS total_length_ms,
                    GROUP_CONCAT(DISTINCT t.format) AS formats,
                    r.label,
                    SUM(CASE WHEN t.missing != 0 THEN 1 ELSE 0 END) AS missing_tracks
             FROM tracks t
             JOIN releases r ON r.id = t.release_id
             LEFT JOIN works w ON w.id = t.work_id
             {where_sql}
             GROUP BY r.id
             ORDER BY {order_sql}{limit_sql}"
        );

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params.iter()), |row| {
            let idiom_raw: String = row.get(4)?;
            let track_count: i64 = row.get(5)?;
            let total_length_ms: i64 = row.get(6)?;
            let formats_raw: Option<String> = row.get(7)?;
            let missing_tracks: i64 = row.get(9)?;
            let formats: Vec<String> = formats_raw
                .unwrap_or_default()
                .split(',')
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            Ok(ReleaseRow {
                id: row.get(0)?,
                title: row.get(1)?,
                album_artist: row.get(2)?,
                year: row.get(3)?,
                idiom: idiom_raw.parse().unwrap_or(Idiom::Album),
                track_count: track_count.max(0) as usize,
                total_length_ms: total_length_ms.max(0) as u64,
                formats,
                label: row.get(8)?,
                missing_tracks: missing_tracks.max(0) as usize,
            })
        })?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn show_releases(
        &self,
        query: &Query,
        opts: &ListOptions,
    ) -> Result<Vec<ReleaseDetail>, StoreError> {
        let matched = self.query_releases(query, opts)?;
        let mut out = Vec::with_capacity(matched.len());
        for rel in matched {
            if let Some(detail) = self.load_release_detail(rel.id, opts.include_missing)? {
                out.push(detail);
            }
        }
        Ok(out)
    }

    pub fn load_release_detail(
        &self,
        release_id: i64,
        include_missing: bool,
    ) -> Result<Option<ReleaseDetail>, StoreError> {
        let release = self
            .conn
            .query_row(
                "SELECT id, title, album_artist, year, original_year, idiom, label, catalog_number,
                        mb_release_id, mb_release_group_id, art_path, provenance_source, provenance_confidence
                 FROM releases WHERE id = ?1",
                [release_id],
                |row| {
                    let idiom_raw: String = row.get(5)?;
                    let prov_raw: String = row.get(11)?;
                    Ok(ReleaseDetail {
                        id: row.get(0)?,
                        title: row.get(1)?,
                        album_artist: row.get(2)?,
                        year: row.get(3)?,
                        original_year: row.get(4)?,
                        idiom: idiom_raw.parse().unwrap_or(Idiom::Album),
                        label: row.get(6)?,
                        catalog_number: row.get(7)?,
                        mb_release_id: row.get(8)?,
                        mb_release_group_id: row.get(9)?,
                        art_path: row.get(10)?,
                        provenance: Provenance {
                            source: prov_raw.parse().unwrap_or(ProvenanceSource::Local),
                            confidence: row.get(12)?,
                        },
                        attrs: BTreeMap::new(),
                        tracks: Vec::new(),
                    })
                },
            )
            .optional()?;

        let Some(mut release) = release else {
            return Ok(None);
        };

        {
            let mut stmt = self
                .conn
                .prepare("SELECT key, value FROM release_attrs WHERE release_id = ?1")?;
            let rows = stmt.query_map([release_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (k, v) = row?;
                release.attrs.insert(k, v);
            }
        }

        let missing_clause = if include_missing {
            ""
        } else {
            " AND t.missing = 0"
        };
        let sql = format!(
            "SELECT t.id, t.release_id, t.rel_path, t.size_bytes, t.head_hash, t.title, t.artist,
                    t.album_artist, t.album, t.genre, t.disc_number, t.disc_total,
                    t.track_number, t.track_total, w.title, t.movement, t.movement_number,
                    COALESCE(t.year, r.year), t.length_ms, t.format, t.lossless,
                    t.sample_rate, t.bit_depth, t.channels, t.bitrate_kbps,
                    t.isrc, t.mb_recording_id, t.mb_track_id, t.acoustid_id,
                    t.provenance_source, t.provenance_confidence, t.missing
             FROM tracks t
             JOIN releases r ON r.id = t.release_id
             LEFT JOIN works w ON w.id = t.work_id
             WHERE t.release_id = ?1{missing_clause}
             ORDER BY COALESCE(t.disc_number, 1), COALESCE(t.track_number, 0), t.rel_path"
        );

        let mut stmt = self.conn.prepare(&sql)?;
        let track_rows = stmt.query_map([release_id], |row| {
            let size: i64 = row.get(3)?;
            let length_ms: i64 = row.get(18)?;
            let lossless: i64 = row.get(20)?;
            let prov_raw: String = row.get(29)?;
            let missing: i64 = row.get(31)?;
            Ok(TrackDetail {
                id: row.get(0)?,
                release_id: row.get(1)?,
                rel_path: row.get(2)?,
                size_bytes: size.max(0) as u64,
                head_hash: row.get(4)?,
                title: row.get(5)?,
                artist: row.get(6)?,
                album_artist: row.get(7)?,
                album: row.get(8)?,
                genre: row.get(9)?,
                disc_number: row.get::<_, Option<i64>>(10)?.map(|v| v as u32),
                disc_total: row.get::<_, Option<i64>>(11)?.map(|v| v as u32),
                track_number: row.get::<_, Option<i64>>(12)?.map(|v| v as u32),
                track_total: row.get::<_, Option<i64>>(13)?.map(|v| v as u32),
                work: row.get(14)?,
                movement: row.get(15)?,
                movement_number: row.get::<_, Option<i64>>(16)?.map(|v| v as u32),
                year: row.get(17)?,
                length_ms: length_ms.max(0) as u64,
                format: row.get(19)?,
                lossless: lossless != 0,
                sample_rate: row.get::<_, Option<i64>>(21)?.map(|v| v as u32),
                bit_depth: row.get::<_, Option<i64>>(22)?.map(|v| v as u8),
                channels: row.get::<_, Option<i64>>(23)?.map(|v| v as u8),
                bitrate_kbps: row.get::<_, Option<i64>>(24)?.map(|v| v as u32),
                isrc: row.get(25)?,
                mb_recording_id: row.get(26)?,
                mb_track_id: row.get(27)?,
                acoustid_id: row.get(28)?,
                provenance: Provenance {
                    source: prov_raw.parse().unwrap_or(ProvenanceSource::Local),
                    confidence: row.get(30)?,
                },
                missing: missing != 0,
                credits: Vec::new(),
                attrs: BTreeMap::new(),
            })
        })?;

        let mut tracks = Vec::new();
        for track_res in track_rows {
            let mut track = track_res?;
            track.credits = self.load_track_credits(track.id)?;
            track.attrs = self.load_track_attrs(track.id)?;
            tracks.push(track);
        }
        release.tracks = tracks;
        Ok(Some(release))
    }

    fn load_track_credits(&self, track_id: i64) -> Result<Vec<Credit>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT role, name, instrument, mb_artist_id FROM credits WHERE track_id = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map([track_id], |row| {
            let role_raw: String = row.get(0)?;
            Ok(Credit {
                role: role_raw.parse().unwrap_or(CreditRole::Artist),
                name: row.get(1)?,
                instrument: row.get(2)?,
                mb_artist_id: row.get(3)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    fn load_track_attrs(&self, track_id: i64) -> Result<BTreeMap<String, String>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT key, value FROM track_attrs WHERE track_id = ?1")?;
        let rows = stmt.query_map([track_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (k, v) = row?;
            out.insert(k, v);
        }
        Ok(out)
    }
}

fn register_functions(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.create_scalar_function(
        "clio_regexp",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let pattern = ctx.get::<String>(0)?;
            let value = ctx.get::<Option<String>>(1)?;
            let Some(text) = value else {
                return Ok(false);
            };
            let re = RegexBuilder::new(&pattern)
                .case_insensitive(true)
                .build()
                .map_err(|e| rusqlite::Error::UserFunctionError(Box::new(e)))?;
            Ok(re.is_match(&text))
        },
    )
}

fn upsert_scanned_track(
    tx: &rusqlite::Transaction<'_>,
    track: &ScannedTrack,
    now_secs: i64,
) -> Result<bool, StoreError> {
    let release_id = upsert_release(tx, track, now_secs)?;
    let work_id = match &track.work {
        Some(work_title) => Some(upsert_work(
            tx,
            work_title,
            track.work_composer.as_deref(),
            track.mb_work_id.as_deref(),
        )?),
        None => None,
    };

    for (key, value) in &track.inferred_release_attrs {
        tx.execute(
            "INSERT OR IGNORE INTO release_attrs (release_id, key, value, value_folded)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                release_id,
                key.to_ascii_lowercase(),
                value,
                fold_search_text(value)
            ],
        )?;
    }

    let existing_id: Option<i64> = tx
        .query_row(
            "SELECT id FROM tracks WHERE rel_path = ?1",
            [&track.rel_path],
            |row| row.get(0),
        )
        .optional()?;

    let title_folded = fold_search_text(&track.title);
    let artist_folded = fold_search_text(&track.artist);
    let album_artist_folded = fold_search_text(&track.album_artist);
    let album_folded = fold_search_text(&track.album);
    let genre_folded = track.genre.as_deref().map(fold_search_text);
    let movement_folded = track.movement.as_deref().map(fold_search_text);
    let provenance_source = if track.mb_recording_id.is_some() || track.mb_release_id.is_some() {
        ProvenanceSource::MusicBrainz
    } else {
        ProvenanceSource::Local
    };

    let (track_id, was_insert) = match existing_id {
        Some(id) => {
            tx.execute(
                "UPDATE tracks SET
                    release_id = ?1, work_id = ?2, size_bytes = ?3, mtime_secs = ?4, head_hash = ?5,
                    title = ?6, title_folded = ?7, artist = ?8, artist_folded = ?9,
                    album_artist = ?10, album_artist_folded = ?11, album = ?12, album_folded = ?13,
                    genre = ?14, genre_folded = ?15, disc_number = ?16, disc_total = ?17,
                    track_number = ?18, track_total = ?19, movement = ?20, movement_folded = ?21,
                    movement_number = ?22, year = ?23, length_ms = ?24, format = ?25, lossless = ?26,
                    sample_rate = ?27, bit_depth = ?28, channels = ?29, bitrate_kbps = ?30,
                    isrc = ?31, mb_recording_id = ?32, mb_track_id = ?33, acoustid_id = ?34,
                    provenance_source = ?35, missing = 0, updated_at = ?36
                 WHERE id = ?37",
                params![
                    release_id,
                    work_id,
                    track.size_bytes as i64,
                    track.mtime_secs,
                    track.head_hash,
                    track.title,
                    title_folded,
                    track.artist,
                    artist_folded,
                    track.album_artist,
                    album_artist_folded,
                    track.album,
                    album_folded,
                    track.genre,
                    genre_folded,
                    track.disc_number.map(i64::from),
                    track.disc_total.map(i64::from),
                    track.track_number.map(i64::from),
                    track.track_total.map(i64::from),
                    track.movement,
                    movement_folded,
                    track.movement_number.map(i64::from),
                    track.year,
                    track.length_ms as i64,
                    track.format.as_str(),
                    i64::from(track.lossless),
                    track.sample_rate.map(i64::from),
                    track.bit_depth.map(i64::from),
                    track.channels.map(i64::from),
                    track.bitrate_kbps.map(i64::from),
                    track.isrc,
                    track.mb_recording_id,
                    track.mb_track_id,
                    track.acoustid_id,
                    provenance_source.as_str(),
                    now_secs,
                    id,
                ],
            )?;
            (id, false)
        }
        None => {
            tx.execute(
                "INSERT INTO tracks (
                    release_id, work_id, rel_path, size_bytes, mtime_secs, head_hash,
                    title, title_folded, artist, artist_folded, album_artist, album_artist_folded,
                    album, album_folded, genre, genre_folded, disc_number, disc_total,
                    track_number, track_total, movement, movement_folded, movement_number,
                    year, length_ms, format, lossless, sample_rate, bit_depth, channels,
                    bitrate_kbps, isrc, mb_recording_id, mb_track_id, acoustid_id,
                    provenance_source, provenance_confidence, missing, added_at, updated_at
                ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6,
                    ?7, ?8, ?9, ?10, ?11, ?12,
                    ?13, ?14, ?15, ?16, ?17, ?18,
                    ?19, ?20, ?21, ?22, ?23,
                    ?24, ?25, ?26, ?27, ?28, ?29, ?30,
                    ?31, ?32, ?33, ?34, ?35,
                    ?36, NULL, 0, ?37, ?37
                )",
                params![
                    release_id,
                    work_id,
                    track.rel_path,
                    track.size_bytes as i64,
                    track.mtime_secs,
                    track.head_hash,
                    track.title,
                    title_folded,
                    track.artist,
                    artist_folded,
                    track.album_artist,
                    album_artist_folded,
                    track.album,
                    album_folded,
                    track.genre,
                    genre_folded,
                    track.disc_number.map(i64::from),
                    track.disc_total.map(i64::from),
                    track.track_number.map(i64::from),
                    track.track_total.map(i64::from),
                    track.movement,
                    movement_folded,
                    track.movement_number.map(i64::from),
                    track.year,
                    track.length_ms as i64,
                    track.format.as_str(),
                    i64::from(track.lossless),
                    track.sample_rate.map(i64::from),
                    track.bit_depth.map(i64::from),
                    track.channels.map(i64::from),
                    track.bitrate_kbps.map(i64::from),
                    track.isrc,
                    track.mb_recording_id,
                    track.mb_track_id,
                    track.acoustid_id,
                    provenance_source.as_str(),
                    now_secs,
                ],
            )?;
            (tx.last_insert_rowid(), true)
        }
    };

    replace_track_credits_and_fts(
        tx,
        track_id,
        track,
        &title_folded,
        &artist_folded,
        &album_artist_folded,
        &album_folded,
        genre_folded.as_deref(),
        movement_folded.as_deref(),
    )?;

    Ok(was_insert)
}

#[allow(clippy::too_many_arguments)]
fn replace_track_credits_and_fts(
    tx: &rusqlite::Transaction<'_>,
    track_id: i64,
    track: &ScannedTrack,
    title_folded: &str,
    artist_folded: &str,
    album_artist_folded: &str,
    album_folded: &str,
    genre_folded: Option<&str>,
    movement_folded: Option<&str>,
) -> Result<(), StoreError> {
    tx.execute("DELETE FROM credits WHERE track_id = ?1", [track_id])?;
    let mut credit_names = Vec::with_capacity(track.credits.len());
    for credit in &track.credits {
        let name_folded = fold_search_text(&credit.name);
        let instrument_folded = credit.instrument.as_deref().map(fold_search_text);
        tx.execute(
            "INSERT INTO credits (track_id, role, name, name_folded, instrument, instrument_folded, mb_artist_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                track_id,
                credit.role.as_str(),
                credit.name,
                name_folded,
                credit.instrument,
                instrument_folded,
                credit.mb_artist_id,
            ],
        )?;
        credit_names.push(name_folded);
    }

    let credits_fts = credit_names.join(" ");
    let work_fts = [
        track.work.as_deref().map(fold_search_text),
        movement_folded.map(str::to_owned),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" ");
    let label_fts = track
        .label
        .as_deref()
        .map(fold_search_text)
        .unwrap_or_default();

    tx.execute("DELETE FROM tracks_fts WHERE rowid = ?1", [track_id])?;
    tx.execute(
        "INSERT INTO tracks_fts (rowid, title, artist, album_artist, album, work, credits, genre, label)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            track_id,
            title_folded,
            artist_folded,
            album_artist_folded,
            album_folded,
            work_fts,
            credits_fts,
            genre_folded.unwrap_or_default(),
            label_fts,
        ],
    )?;

    Ok(())
}

fn upsert_release(
    tx: &rusqlite::Transaction<'_>,
    track: &ScannedTrack,
    now_secs: i64,
) -> Result<i64, StoreError> {
    let release_key = match &track.mb_release_id {
        Some(mbid) => format!("mb:{mbid}"),
        None => format!(
            "local:{}:{}:{}",
            fold_search_text(&track.album_artist),
            fold_search_text(&track.album),
            fold_search_text(&track.dir_hint),
        ),
    };
    let title_folded = fold_search_text(&track.album);
    let album_artist_folded = fold_search_text(&track.album_artist);
    let label_folded = track.label.as_deref().map(fold_search_text);
    let provenance_source = if track.mb_release_id.is_some() {
        ProvenanceSource::MusicBrainz
    } else {
        ProvenanceSource::Local
    };

    if let Some((id, existing_idiom)) = tx
        .query_row(
            "SELECT id, idiom FROM releases WHERE release_key = ?1",
            [&release_key],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?
    {
        // Upgrade default 'album' idiom when a later track carries a stronger idiom signal.
        let next_idiom = if existing_idiom == Idiom::Album.as_str() && track.idiom != Idiom::Album {
            track.idiom.as_str()
        } else {
            existing_idiom.as_str()
        };
        tx.execute(
            "UPDATE releases SET
                title = ?1, title_folded = ?2, album_artist = ?3, album_artist_folded = ?4,
                year = COALESCE(?5, year), original_year = COALESCE(?6, original_year),
                idiom = ?7, label = COALESCE(?8, label), label_folded = COALESCE(?9, label_folded),
                catalog_number = COALESCE(?10, catalog_number),
                mb_release_id = COALESCE(?11, mb_release_id),
                mb_release_group_id = COALESCE(?12, mb_release_group_id),
                art_path = COALESCE(?13, art_path),
                updated_at = ?14
             WHERE id = ?15",
            params![
                track.album,
                title_folded,
                track.album_artist,
                album_artist_folded,
                track.year,
                track.original_year,
                next_idiom,
                track.label,
                label_folded,
                track.catalog_number,
                track.mb_release_id,
                track.mb_release_group_id,
                track.art_path,
                now_secs,
                id,
            ],
        )?;
        return Ok(id);
    }

    tx.execute(
        "INSERT INTO releases (
            release_key, title, title_folded, album_artist, album_artist_folded,
            year, original_year, idiom, label, label_folded, catalog_number,
            mb_release_id, mb_release_group_id, provenance_source, provenance_confidence,
            art_path, added_at, updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, NULL, ?15, ?16, ?16)",
        params![
            release_key,
            track.album,
            title_folded,
            track.album_artist,
            album_artist_folded,
            track.year,
            track.original_year,
            track.idiom.as_str(),
            track.label,
            label_folded,
            track.catalog_number,
            track.mb_release_id,
            track.mb_release_group_id,
            provenance_source.as_str(),
            track.art_path,
            now_secs,
        ],
    )?;
    Ok(tx.last_insert_rowid())
}

fn upsert_work(
    tx: &rusqlite::Transaction<'_>,
    title: &str,
    composer: Option<&str>,
    mb_work_id: Option<&str>,
) -> Result<i64, StoreError> {
    let title_folded = fold_search_text(title);
    let work_key = match mb_work_id {
        Some(mbid) => format!("mb:{mbid}"),
        None => format!(
            "local:{}:{}",
            composer.map(fold_search_text).unwrap_or_default(),
            title_folded
        ),
    };
    if let Some(id) = tx
        .query_row(
            "SELECT id FROM works WHERE work_key = ?1",
            [&work_key],
            |row| row.get(0),
        )
        .optional()?
    {
        return Ok(id);
    }
    tx.execute(
        "INSERT INTO works (work_key, title, title_folded, composer, mb_work_id)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![work_key, title, title_folded, composer, mb_work_id],
    )?;
    Ok(tx.last_insert_rowid())
}

fn build_where(
    query: &Query,
    opts: &ListOptions,
    now_secs: i64,
) -> Result<(String, Vec<SqlValue>), StoreError> {
    let mut parts = Vec::new();
    let mut params = Vec::new();

    if opts.only_missing {
        parts.push("t.missing != 0".to_string());
    } else if !opts.include_missing {
        parts.push("t.missing = 0".to_string());
    }

    for clause in &query.clauses {
        let expr = compile_clause(clause, opts, now_secs, &mut params)?;
        parts.push(expr);
    }

    if parts.is_empty() {
        Ok((String::new(), params))
    } else {
        Ok((format!("WHERE {}", parts.join(" AND ")), params))
    }
}

fn compile_clause(
    clause: &Clause,
    opts: &ListOptions,
    now_secs: i64,
    params: &mut Vec<SqlValue>,
) -> Result<String, StoreError> {
    let inner = match &clause.predicate {
        Predicate::Text { text } => {
            let fts = to_fts_query(text);
            if fts.is_empty() {
                "1 = 1".to_string()
            } else {
                let p = push_param(params, SqlValue::Text(fts));
                format!("t.id IN (SELECT rowid FROM tracks_fts WHERE tracks_fts MATCH ?{p})")
            }
        }
        Predicate::Field { key, value } => compile_field(key, value, opts, now_secs, params)?,
    };

    if clause.negated {
        Ok(format!("NOT ({inner})"))
    } else {
        Ok(inner)
    }
}

fn compile_field(
    key: &FieldKey,
    value: &FieldValue,
    opts: &ListOptions,
    now_secs: i64,
    params: &mut Vec<SqlValue>,
) -> Result<String, StoreError> {
    match key {
        FieldKey::Title => match_text_col("t.title_folded", "t.title", value, params),
        FieldKey::Album => match_text_col("t.album_folded", "t.album", value, params),
        FieldKey::Genre => match_text_col("t.genre_folded", "t.genre", value, params),
        FieldKey::Label => match_text_col("r.label_folded", "r.label", value, params),
        FieldKey::Artist => {
            let direct = match_text_col("t.artist_folded", "t.artist", value, params)?;
            let credit = match_credit_role(&["artist"], value, params)?;
            Ok(format!("({direct} OR {credit})"))
        }
        FieldKey::AlbumArtist => {
            let direct = match_text_col("t.album_artist_folded", "t.album_artist", value, params)?;
            let credit = match_credit_role(&["album_artist"], value, params)?;
            Ok(format!("({direct} OR {credit})"))
        }
        FieldKey::Composer => match_credit_role(&["composer", "original_composer"], value, params),
        FieldKey::Performer => match_credit_role(&["performer", "artist"], value, params),
        FieldKey::Sung => match_sung_credit(value, params),
        FieldKey::Conductor => match_credit_role(&["conductor"], value, params),
        FieldKey::Arranger => match_credit_role(&["arranger"], value, params),
        FieldKey::Producer => match_credit_role(&["producer"], value, params),
        FieldKey::Engineer => match_credit_role(&["engineer", "mixer"], value, params),
        FieldKey::Work => {
            let work = match_text_col("w.title_folded", "w.title", value, params)?;
            let mov = match_text_col("t.movement_folded", "t.movement", value, params)?;
            Ok(format!("({work} OR {mov})"))
        }
        FieldKey::Format => compile_format(value, params),
        FieldKey::Idiom => compile_idiom(value, params),
        FieldKey::Provenance => compile_provenance(value, opts.approx_threshold, params),
        FieldKey::Year => match value {
            FieldValue::Year(filter) => Ok(compile_year(*filter, params)),
            _ => Ok("0 = 1".to_string()),
        },
        FieldKey::Added => compile_added(value, now_secs, params),
        FieldKey::Attr(attr_key) => compile_attr(attr_key, value, params),
    }
}

fn match_text_col(
    folded_col: &str,
    raw_col: &str,
    value: &FieldValue,
    params: &mut Vec<SqlValue>,
) -> Result<String, StoreError> {
    match value {
        FieldValue::Text { value } => {
            let folded = fold_search_text(value);
            let p = push_param(params, SqlValue::Text(format!("%{folded}%")));
            Ok(format!("{folded_col} LIKE ?{p}"))
        }
        FieldValue::Regex { pattern } => {
            validate_regex(pattern)?;
            let p = push_param(params, SqlValue::Text(pattern.clone()));
            Ok(format!("clio_regexp(?{p}, {raw_col})"))
        }
        FieldValue::Year(_) => Ok("0 = 1".to_string()),
    }
}

fn match_credit_role(
    roles: &[&str],
    value: &FieldValue,
    params: &mut Vec<SqlValue>,
) -> Result<String, StoreError> {
    let role_list = roles
        .iter()
        .map(|r| {
            let p = push_param(params, SqlValue::Text((*r).to_string()));
            format!("?{p}")
        })
        .collect::<Vec<_>>()
        .join(", ");

    let pred = match value {
        FieldValue::Text { value } => {
            let folded = fold_search_text(value);
            let p = push_param(params, SqlValue::Text(format!("%{folded}%")));
            format!("c.name_folded LIKE ?{p}")
        }
        FieldValue::Regex { pattern } => {
            validate_regex(pattern)?;
            let p = push_param(params, SqlValue::Text(pattern.clone()));
            format!("clio_regexp(?{p}, c.name)")
        }
        FieldValue::Year(_) => return Ok("0 = 1".to_string()),
    };

    Ok(format!(
        "EXISTS (SELECT 1 FROM credits c WHERE c.track_id = t.id AND c.role IN ({role_list}) AND {pred})"
    ))
}

fn match_sung_credit(value: &FieldValue, params: &mut Vec<SqlValue>) -> Result<String, StoreError> {
    let pred = match value {
        FieldValue::Text { value } => {
            let folded = fold_search_text(value);
            let p = push_param(params, SqlValue::Text(format!("%{folded}%")));
            format!("c.name_folded LIKE ?{p}")
        }
        FieldValue::Regex { pattern } => {
            validate_regex(pattern)?;
            let p = push_param(params, SqlValue::Text(pattern.clone()));
            format!("clio_regexp(?{p}, c.name)")
        }
        FieldValue::Year(_) => return Ok("0 = 1".to_string()),
    };

    Ok(format!(
        "EXISTS (SELECT 1 FROM credits c WHERE c.track_id = t.id AND c.role = 'performer' AND {pred} \
         AND (c.instrument_folded LIKE '%vocal%' OR c.instrument_folded LIKE '%voice%' \
              OR c.instrument_folded LIKE '%soprano%' OR c.instrument_folded LIKE '%alto%' \
              OR c.instrument_folded LIKE '%tenor%' OR c.instrument_folded LIKE '%baritone%' \
              OR c.instrument_folded LIKE '%choir%' OR c.instrument_folded LIKE '%chorus%' \
              OR c.instrument_folded LIKE '%sing%'))"
    ))
}

fn compile_format(value: &FieldValue, params: &mut Vec<SqlValue>) -> Result<String, StoreError> {
    match value {
        FieldValue::Text { value } => match value.to_ascii_lowercase().as_str() {
            "lossless" => Ok("t.lossless = 1".to_string()),
            "lossy" => Ok("t.lossless = 0".to_string()),
            other => {
                let canonical: AudioFormat = other.parse().unwrap();
                let p = push_param(params, SqlValue::Text(canonical.as_str().to_string()));
                Ok(format!("t.format = ?{p}"))
            }
        },
        FieldValue::Regex { pattern } => {
            validate_regex(pattern)?;
            let p = push_param(params, SqlValue::Text(pattern.clone()));
            Ok(format!("clio_regexp(?{p}, t.format)"))
        }
        FieldValue::Year(_) => Ok("0 = 1".to_string()),
    }
}

fn compile_idiom(value: &FieldValue, params: &mut Vec<SqlValue>) -> Result<String, StoreError> {
    match value {
        FieldValue::Text { value } => {
            let canonical = value
                .parse::<Idiom>()
                .map(|i| i.as_str().to_string())
                .unwrap_or_else(|_| value.to_ascii_lowercase());
            let p = push_param(params, SqlValue::Text(canonical));
            Ok(format!("r.idiom = ?{p}"))
        }
        FieldValue::Regex { pattern } => {
            validate_regex(pattern)?;
            let p = push_param(params, SqlValue::Text(pattern.clone()));
            Ok(format!("clio_regexp(?{p}, r.idiom)"))
        }
        FieldValue::Year(_) => Ok("0 = 1".to_string()),
    }
}

fn compile_provenance(
    value: &FieldValue,
    approx_threshold: f64,
    params: &mut Vec<SqlValue>,
) -> Result<String, StoreError> {
    let FieldValue::Text { value } = value else {
        return Ok("0 = 1".to_string());
    };
    match value.to_ascii_lowercase().as_str() {
        "approx" | "uncertain" => {
            let p = push_param(params, SqlValue::Real(approx_threshold));
            Ok(format!(
                "(t.provenance_confidence IS NOT NULL AND t.provenance_confidence < ?{p})"
            ))
        }
        other => {
            let canonical = other
                .parse::<ProvenanceSource>()
                .map(|s| s.as_str().to_string())
                .unwrap_or_else(|_| other.to_string());
            let p = push_param(params, SqlValue::Text(canonical));
            Ok(format!("t.provenance_source = ?{p}"))
        }
    }
}

fn compile_year(filter: YearFilter, params: &mut Vec<SqlValue>) -> String {
    let mut parts = Vec::new();
    if let Some(start) = filter.start {
        let p = push_param(params, SqlValue::Integer(i64::from(start)));
        parts.push(format!("COALESCE(t.year, r.year) >= ?{p}"));
    }
    if let Some(end) = filter.end {
        let p = push_param(params, SqlValue::Integer(i64::from(end)));
        parts.push(format!("COALESCE(t.year, r.year) <= ?{p}"));
    }
    if parts.is_empty() {
        "1 = 1".to_string()
    } else {
        format!("({})", parts.join(" AND "))
    }
}

fn compile_added(
    value: &FieldValue,
    now_secs: i64,
    params: &mut Vec<SqlValue>,
) -> Result<String, StoreError> {
    let FieldValue::Text { value } = value else {
        return Err(StoreError::InvalidAddedFilter("expected duration".into()));
    };
    let trimmed = value.strip_prefix("last:").unwrap_or(value);
    let secs = parse_duration_secs(trimmed)
        .ok_or_else(|| StoreError::InvalidAddedFilter(value.clone()))?;
    let cutoff = now_secs.saturating_sub(secs);
    let p = push_param(params, SqlValue::Integer(cutoff));
    Ok(format!("t.added_at >= ?{p}"))
}

fn parse_duration_secs(raw: &str) -> Option<i64> {
    if raw.len() < 2 {
        return None;
    }
    let (num_str, unit) = raw.split_at(raw.len() - 1);
    let num: i64 = num_str.parse().ok()?;
    let mult = match unit.to_ascii_lowercase().as_str() {
        "h" => 3600,
        "d" => 86_400,
        "w" => 7 * 86_400,
        "m" => 30 * 86_400,
        "y" => 365 * 86_400,
        _ => return None,
    };
    num.checked_mul(mult)
}

fn compile_attr(
    attr_key: &str,
    value: &FieldValue,
    params: &mut Vec<SqlValue>,
) -> Result<String, StoreError> {
    let key_param = push_param(params, SqlValue::Text(attr_key.to_ascii_lowercase()));
    match value {
        FieldValue::Text { value } => {
            let folded = fold_search_text(value);
            let val_param = push_param(params, SqlValue::Text(folded));
            Ok(format!(
                "(EXISTS (SELECT 1 FROM track_attrs ta WHERE ta.track_id = t.id AND ta.key = ?{key_param} AND ta.value_folded = ?{val_param}) \
                  OR EXISTS (SELECT 1 FROM release_attrs ra WHERE ra.release_id = r.id AND ra.key = ?{key_param} AND ra.value_folded = ?{val_param}))"
            ))
        }
        FieldValue::Regex { pattern } => {
            validate_regex(pattern)?;
            let pat_param = push_param(params, SqlValue::Text(pattern.clone()));
            Ok(format!(
                "(EXISTS (SELECT 1 FROM track_attrs ta WHERE ta.track_id = t.id AND ta.key = ?{key_param} AND clio_regexp(?{pat_param}, ta.value)) \
                  OR EXISTS (SELECT 1 FROM release_attrs ra WHERE ra.release_id = r.id AND ra.key = ?{key_param} AND clio_regexp(?{pat_param}, ra.value)))"
            ))
        }
        FieldValue::Year(_) => Ok("0 = 1".to_string()),
    }
}

fn validate_regex(pattern: &str) -> Result<(), StoreError> {
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .build()
        .map(|_| ())
        .map_err(|source| StoreError::InvalidRegex {
            pattern: pattern.to_string(),
            source,
        })
}

fn to_fts_query(raw: &str) -> String {
    let folded = fold_search_text(raw);
    folded
        .split(|c: char| !c.is_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .map(|tok| format!("\"{tok}\"*"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn push_param(params: &mut Vec<SqlValue>, value: SqlValue) -> usize {
    params.push(value);
    params.len()
}

fn track_order_sql(sort: SortBy, desc: bool) -> &'static str {
    match (sort, desc) {
        (SortBy::Library, false) => {
            "t.album_artist_folded, COALESCE(t.year, r.year, 9999), t.album_folded, COALESCE(t.disc_number, 1), COALESCE(t.track_number, 0), t.rel_path"
        }
        (SortBy::Library, true) => {
            "t.album_artist_folded DESC, COALESCE(t.year, r.year, 0) DESC, t.album_folded DESC, COALESCE(t.disc_number, 1), COALESCE(t.track_number, 0), t.rel_path"
        }
        (SortBy::Title, false) => "t.title_folded, t.rel_path",
        (SortBy::Title, true) => "t.title_folded DESC, t.rel_path",
        (SortBy::Artist, false) => "t.artist_folded, t.album_folded, COALESCE(t.track_number, 0)",
        (SortBy::Artist, true) => {
            "t.artist_folded DESC, t.album_folded, COALESCE(t.track_number, 0)"
        }
        (SortBy::Album, false) => {
            "t.album_folded, COALESCE(t.disc_number, 1), COALESCE(t.track_number, 0)"
        }
        (SortBy::Album, true) => {
            "t.album_folded DESC, COALESCE(t.disc_number, 1), COALESCE(t.track_number, 0)"
        }
        (SortBy::Year, false) => "COALESCE(t.year, r.year, 9999), t.album_folded, t.rel_path",
        (SortBy::Year, true) => "COALESCE(t.year, r.year, 0) DESC, t.album_folded, t.rel_path",
        (SortBy::Length, false) => "t.length_ms, t.rel_path",
        (SortBy::Length, true) => "t.length_ms DESC, t.rel_path",
        (SortBy::Added, false) => "t.added_at, t.rel_path",
        (SortBy::Added, true) => "t.added_at DESC, t.rel_path",
        (SortBy::Path, false) => "t.rel_path",
        (SortBy::Path, true) => "t.rel_path DESC",
    }
}

fn release_order_sql(sort: SortBy, desc: bool) -> &'static str {
    match (sort, desc) {
        (SortBy::Library | SortBy::Artist, false) => {
            "r.album_artist_folded, COALESCE(r.year, 9999), r.title_folded"
        }
        (SortBy::Library | SortBy::Artist, true) => {
            "r.album_artist_folded DESC, COALESCE(r.year, 0) DESC, r.title_folded DESC"
        }
        (SortBy::Title | SortBy::Album | SortBy::Path, false) => {
            "r.title_folded, r.album_artist_folded"
        }
        (SortBy::Title | SortBy::Album | SortBy::Path, true) => {
            "r.title_folded DESC, r.album_artist_folded DESC"
        }
        (SortBy::Year, false) => "COALESCE(r.year, 9999), r.title_folded",
        (SortBy::Year, true) => "COALESCE(r.year, 0) DESC, r.title_folded",
        (SortBy::Length, false) => "total_length_ms, r.title_folded",
        (SortBy::Length, true) => "total_length_ms DESC, r.title_folded",
        (SortBy::Added, false) => "r.added_at, r.title_folded",
        (SortBy::Added, true) => "r.added_at DESC, r.title_folded",
    }
}

fn map_queue_entry_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<QueueEntry> {
    let idiom_raw: String = row.get(8)?;
    let length_ms: i64 = row.get(11)?;
    Ok(QueueEntry {
        track_id: row.get(0)?,
        release_id: row.get(1)?,
        work_id: row.get(2)?,
        rel_path: row.get(3)?,
        title: row.get(4)?,
        artist: row.get(5)?,
        album_artist: row.get(6)?,
        album: row.get(7)?,
        idiom: idiom_raw.parse().unwrap_or(Idiom::Album),
        disc_number: row.get::<_, Option<i64>>(9)?.map(|v| v as u32),
        track_number: row.get::<_, Option<i64>>(10)?.map(|v| v as u32),
        length_ms: length_ms.max(0) as u64,
        format: row.get(12)?,
        art_path: row.get(13)?,
    })
}

pub fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_track() -> ScannedTrack {
        ScannedTrack {
            rel_path: "Soundtracks/Games/T/Tyranny/01 Terratus.flac".to_string(),
            dir_hint: "Soundtracks/Games/T/Tyranny".to_string(),
            size_bytes: 12_345,
            mtime_secs: 1_700_000_000,
            head_hash: "abc123".to_string(),
            title: "Terratus".to_string(),
            artist: "Justin E. Bell".to_string(),
            album_artist: "Justin E. Bell".to_string(),
            album: "Tyranny Official Soundtrack".to_string(),
            genre: Some("Soundtrack".to_string()),
            disc_number: Some(1),
            disc_total: Some(1),
            track_number: Some(1),
            track_total: Some(43),
            work: Some("Kyros Theme".to_string()),
            work_composer: Some("Justin E. Bell".to_string()),
            mb_work_id: None,
            movement: Some("I. Overlord".to_string()),
            movement_number: Some(1),
            year: Some(2016),
            release_date: Some("2016-11-10".to_string()),
            original_year: Some(2016),
            original_release_date: Some("2016-11-10".to_string()),
            idiom: Idiom::Score,
            label: Some("Obsidian".to_string()),
            catalog_number: None,
            length_ms: 185_000,
            format: AudioFormat::Flac,
            lossless: true,
            sample_rate: Some(44_100),
            bit_depth: Some(16),
            channels: Some(2),
            bitrate_kbps: Some(900),
            isrc: None,
            mb_recording_id: Some("mb-rec-1".to_string()),
            mb_track_id: None,
            mb_release_id: Some("mb-rel-1".to_string()),
            mb_release_group_id: None,
            acoustid_id: None,
            art_path: Some("Soundtracks/Games/T/Tyranny/cover.jpg".to_string()),
            credits: vec![
                Credit {
                    name: "Justin E. Bell".to_string(),
                    role: CreditRole::Composer,
                    instrument: None,
                    mb_artist_id: None,
                },
                Credit {
                    name: "Joanne Hogg".to_string(),
                    role: CreditRole::Performer,
                    instrument: Some("vocals".to_string()),
                    mb_artist_id: None,
                },
            ],
            inferred_release_attrs: vec![("soundtrack".to_string(), "game".to_string())],
        }
    }

    #[test]
    fn queries_by_credits_work_flex_attrs_fts_and_negation() {
        let mut store = Store::open_in_memory().unwrap();
        let batch = ScanBatch {
            upserts: vec![sample_track()],
            ..Default::default()
        };
        let counts = store.apply_scan_batch(&batch, 1_700_000_100).unwrap();
        assert_eq!(counts.added, 1);

        let opts = ListOptions {
            approx_threshold: 0.92,
            ..Default::default()
        };

        let q = Query::parse(
            r#"composer:"Justin E. Bell" sung:joanne work:kyros soundtrack:game year:2010s format:lossless -format:mp3 tyranny"#,
        )
        .unwrap();
        let tracks = store.query_tracks(&q, &opts).unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].title, "Terratus");

        let miss = Query::parse("not:lossless").unwrap();
        assert!(store.query_tracks(&miss, &opts).unwrap().is_empty());

        let regex_q = Query::parse(r#"title:~"^terra""#).unwrap();
        assert_eq!(store.query_tracks(&regex_q, &opts).unwrap().len(), 1);
    }

    #[test]
    fn counts_cover_every_match_whatever_the_list_limit() {
        let mut store = Store::open_in_memory().unwrap();
        let second = ScannedTrack {
            rel_path: "Live/Berlin/01 Opening.flac".to_string(),
            dir_hint: "Live/Berlin".to_string(),
            head_hash: "def456".to_string(),
            title: "Opening".to_string(),
            album: "Live in Berlin".to_string(),
            idiom: Idiom::Live,
            length_ms: 60_000,
            mb_recording_id: None,
            mb_release_id: None,
            art_path: None,
            ..sample_track()
        };
        let batch = ScanBatch {
            upserts: vec![sample_track(), second],
            ..Default::default()
        };
        store.apply_scan_batch(&batch, 1_700_000_100).unwrap();

        let opts = ListOptions {
            limit: Some(1),
            ..Default::default()
        };
        let all = Query::parse("").unwrap();
        assert_eq!(store.query_tracks(&all, &opts).unwrap().len(), 1);
        assert_eq!(
            store.count_matches(&all, &opts).unwrap(),
            Counts {
                releases: 2,
                tracks: 2,
                length_ms: 245_000
            }
        );

        let live = Query::parse("idiom:live").unwrap();
        assert_eq!(
            store.count_matches(&live, &opts).unwrap(),
            Counts {
                releases: 1,
                tracks: 1,
                length_ms: 60_000
            }
        );
        let none = Query::parse("idiom:spoken").unwrap();
        assert_eq!(
            store.count_matches(&none, &opts).unwrap(),
            Counts::default()
        );
    }

    #[test]
    fn move_preserves_track_id_and_flexible_attrs() {
        let mut store = Store::open_in_memory().unwrap();
        let batch = ScanBatch {
            upserts: vec![sample_track()],
            ..Default::default()
        };
        store.apply_scan_batch(&batch, 1_700_000_100).unwrap();
        let id = store
            .query_tracks(&Query::parse("").unwrap(), &ListOptions::default())
            .unwrap()[0]
            .id;
        store.set_track_attr(id, "mood", "brooding").unwrap();

        let move_batch = ScanBatch {
            moves: vec![MovedFile {
                track_id: id,
                new_rel_path: "Soundtracks/Games/T/Tyranny (FLAC)/01 Terratus.flac".to_string(),
                mtime_secs: 1_700_000_200,
            }],
            ..Default::default()
        };
        let counts = store.apply_scan_batch(&move_batch, 1_700_000_200).unwrap();
        assert_eq!(counts.moved, 1);

        let hits = store
            .query_tracks(
                &Query::parse("mood:brooding").unwrap(),
                &ListOptions::default(),
            )
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, id);
        assert_eq!(
            hits[0].rel_path,
            "Soundtracks/Games/T/Tyranny (FLAC)/01 Terratus.flac"
        );
    }
}
