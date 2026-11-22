//! The library database: scanned tracks with their tags, the scanned roots,
//! the settings, and the listens with what each service has yet to get.
//! A [`Finder`] tells which of its tracks someone else's recording is.
//!
//! Scanned columns are rewritten by every scan. `favorite` is the user's: a
//! scan of files leaves it alone, and a server's track takes the server's.
//!
//! A track the library has several files of is one track: the listings show
//! one of the files, and the others are its copies, marked by every scan.

use std::{
    collections::HashMap,
    fmt::Write as _,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter, types::Value};

/// Rows per page of a listing.
pub const PAGE: u64 = 100;

/// How far apart the lengths of two files of one track may be: one encoder
/// pads the end of a track, another does not.
const SAME_LENGTH_MS: u64 = 2000;

/// The schema, version 4.
const SCHEMA: &str = "
CREATE TABLE tracks (
	id           INTEGER PRIMARY KEY,
	path         TEXT NOT NULL UNIQUE,
	mtime        INTEGER NOT NULL,
	size         INTEGER NOT NULL,
	title        TEXT NOT NULL,
	artist       TEXT NOT NULL,
	album        TEXT NOT NULL,
	album_artist TEXT NOT NULL,
	genre        TEXT NOT NULL,
	year         INTEGER,
	track_no     INTEGER,
	disc_no      INTEGER,
	duration_ms  INTEGER NOT NULL,
	format       TEXT NOT NULL,
	bitrate_kbps INTEGER,
	sample_rate  INTEGER,
	favorite     INTEGER NOT NULL DEFAULT 0,
	remote_id    TEXT,
	recording_id TEXT,
	duplicate_of INTEGER
);
CREATE INDEX tracks_by_album
	ON tracks (album_artist COLLATE NOCASE, album COLLATE NOCASE, disc_no, track_no);
CREATE TABLE roots (path TEXT PRIMARY KEY) WITHOUT ROWID;
CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
CREATE TABLE listens (
	id           INTEGER PRIMARY KEY,
	listened_at  INTEGER NOT NULL,
	title        TEXT NOT NULL,
	artist       TEXT NOT NULL,
	album        TEXT NOT NULL,
	track_no     INTEGER,
	duration_ms  INTEGER NOT NULL,
	recording_id TEXT
);
CREATE TABLE unsent (
	service TEXT NOT NULL,
	listen  INTEGER NOT NULL REFERENCES listens (id),
	PRIMARY KEY (service, listen)
) WITHOUT ROWID;
PRAGMA user_version = 4;
";

/// What turns a version 1 database into version 2: a track may be a server's.
const FROM_1: &str = "
ALTER TABLE tracks ADD COLUMN remote_id TEXT;
PRAGMA user_version = 2;
";

/// What turns version 2 into version 3: a track may name its recording at
/// MusicBrainz, and listens are kept. A file's tags may hold that name
/// already, so the next scan reads every file again.
const FROM_2: &str = "
ALTER TABLE tracks ADD COLUMN recording_id TEXT;
UPDATE tracks SET mtime = 0 WHERE remote_id IS NULL;
CREATE TABLE listens (
	id           INTEGER PRIMARY KEY,
	listened_at  INTEGER NOT NULL,
	title        TEXT NOT NULL,
	artist       TEXT NOT NULL,
	album        TEXT NOT NULL,
	track_no     INTEGER,
	duration_ms  INTEGER NOT NULL,
	recording_id TEXT
);
CREATE TABLE unsent (
	service TEXT NOT NULL,
	listen  INTEGER NOT NULL REFERENCES listens (id),
	PRIMARY KEY (service, listen)
) WITHOUT ROWID;
PRAGMA user_version = 3;
";

/// What turns version 3 into version 4: a file may be a copy of another.
/// Which files are is not SQL's to say: `open` marks them after this step.
const FROM_3: &str = "
ALTER TABLE tracks ADD COLUMN duplicate_of INTEGER;
PRAGMA user_version = 4;
";

/// The columns of a [`Track`], in the order [`track`] reads them.
const TRACK_COLUMNS: &str = "id, path, title, artist, album, genre, year, track_no, disc_no, \
                             duration_ms, format, bitrate_kbps, sample_rate, favorite, remote_id, \
                             album_artist, recording_id, (SELECT shown.path FROM tracks shown \
                             WHERE shown.id = tracks.duplicate_of)";

/// The columns of a [`Listen`], in the order [`listen`] reads them.
const LISTEN_COLUMNS: &str =
    "listened_at, title, artist, album, track_no, duration_ms, recording_id";

/// Library order: by album artist, album, disc and track.
const TRACK_ORDER: &str = " ORDER BY album_artist COLLATE NOCASE, album COLLATE NOCASE, disc_no, \
                           track_no, title COLLATE NOCASE, id";

/// One track of the library.
#[derive(Clone, Debug)]
pub struct Track {
    pub id: i64,
    /// Where the audio is: a file's path, or the URL a server streams it at.
    pub path: String,
    pub title: String,
    /// Empty when the file has no artist tag.
    pub artist: String,
    /// Empty when the file has no album tag.
    pub album: String,
    pub genre: String,
    pub year: Option<u32>,
    pub track_no: Option<u32>,
    pub disc_no: Option<u32>,
    pub duration_ms: u64,
    pub format: String,
    pub bitrate_kbps: Option<u32>,
    pub sample_rate: Option<u32>,
    pub favorite: bool,
    /// The track's id on the server it comes from; `None` for a file.
    pub remote_id: Option<String>,
    /// The artist the album is filed under; the track's artist when the
    /// file names none.
    pub album_artist: String,
    /// The recording's id at MusicBrainz, when the file's tags name it.
    pub recording_id: Option<String>,
    /// The file the listings show in this one's place, when this one is a
    /// copy of it.
    pub copy_of: Option<String>,
}

/// What a scan read about one track: from a file's tags, or from a server's
/// listing.
#[derive(Debug)]
pub struct Scanned {
    pub path: String,
    pub mtime: i64,
    pub size: i64,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    pub genre: String,
    pub year: Option<u32>,
    pub track_no: Option<u32>,
    pub disc_no: Option<u32>,
    pub duration_ms: u64,
    pub format: &'static str,
    pub bitrate_kbps: Option<u32>,
    pub sample_rate: Option<u32>,
    /// The track's id on its server; `None` for a file.
    pub remote_id: Option<String>,
    /// The recording's id at MusicBrainz, when the tags name it.
    pub recording_id: Option<String>,
    /// The server's favorite mark; `None` leaves the library's as it is.
    pub favorite: Option<bool>,
}

/// A file the library already knows, for a scan to compare against.
#[derive(Clone, Copy, Debug)]
pub struct Known {
    pub id: i64,
    pub mtime: i64,
    pub size: i64,
}

/// A track that played long enough to count as listened to.
#[derive(Clone, Debug)]
pub struct Listen {
    /// When it began to play, in seconds since 1970.
    pub listened_at: u64,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub track_no: Option<u32>,
    pub duration_ms: u64,
    /// The recording's id at MusicBrainz, when the track names it.
    pub recording_id: Option<String>,
}

/// A listen as the log shows it.
#[derive(Debug)]
pub struct Logged {
    /// When it began to play, in local time: `2026-11-21 10:31`.
    pub at: String,
    pub listen: Listen,
    /// The services yet to get it, a comma between them; empty when every
    /// service has it.
    pub waiting: String,
}

/// An album: tracks sharing an album and an album artist.
#[derive(Clone, Debug)]
pub struct Album {
    pub album: String,
    pub album_artist: String,
    pub year: Option<u32>,
    pub tracks: u64,
    pub duration_ms: u64,
}

/// An album artist.
#[derive(Clone, Debug)]
pub struct Artist {
    pub name: String,
    pub albums: u64,
    pub tracks: u64,
    pub duration_ms: u64,
}

/// A file the listings leave out, beside the copy of it they show.
#[derive(Debug)]
pub struct Duplicate {
    pub artist: String,
    pub title: String,
    /// The file the listings show.
    pub shown: String,
    /// The file they leave out.
    pub path: String,
    /// How many bytes that file takes.
    pub size: u64,
}

/// What tells two files of the same names apart: a length, and numbers.
struct Numbers {
    id: i64,
    duration_ms: u64,
    track_no: Option<u32>,
    disc_no: Option<u32>,
}

impl Numbers {
    /// Whether `other`, a file of the same names, is the same track.
    fn same(&self, other: &Self) -> bool {
        // Numbers say otherwise when both files have one and the two differ.
        let differ = |a: Option<u32>, b: Option<u32>| a.zip(b).is_some_and(|(a, b)| a != b);
        self.duration_ms.abs_diff(other.duration_ms) <= SAME_LENGTH_MS
            && !differ(self.track_no, other.track_no)
            && !differ(self.disc_no, other.disc_no)
    }
}

/// The library's totals. A track the library has several files of counts
/// once.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub tracks: u64,
    pub albums: u64,
    pub artists: u64,
    pub favorites: u64,
    pub duration_ms: u64,
    /// The files the other totals leave out: copies of the tracks counted.
    pub duplicates: u64,
}

/// A part of the library the tracks listing is narrowed to.
#[derive(Clone, Debug)]
pub enum Scope {
    /// One album.
    Album { album: String, album_artist: String },
    /// Everything by one album artist.
    Artist(String),
}

/// Which of the tracks a listing takes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Pick {
    /// Every track, once.
    #[default]
    All,
    /// The favorites.
    Favorites,
    /// The files the other two leave out: copies of the tracks they list.
    Duplicates,
}

/// Which tracks a listing shows.
#[derive(Clone, Copy, Debug, Default)]
pub struct Filter<'a> {
    /// Words to find in the title, artist or album; blank matches all.
    pub query: &'a str,
    pub pick: Pick,
    /// Only this album or artist.
    pub scope: Option<&'a Scope>,
}

/// Finds the library's tracks by what someone else says of a recording.
#[derive(Debug, Default)]
pub struct Finder {
    /// Tracks by the id of their recording at MusicBrainz.
    recordings: HashMap<String, i64>,
    /// Tracks by their artist and title, both as [`fold`] reads them.
    names: HashMap<(String, String), i64>,
}

impl Finder {
    /// The track of recording `id`, else one by `artist` with the title
    /// `title`, whatever the case and the punctuation of the two.
    pub fn find(&self, id: &str, artist: &str, title: &str) -> Option<i64> {
        let named = || self.names.get(&(fold(artist), fold(title)));
        self.recordings.get(id).or_else(named).copied()
    }
}

/// A connection to the library database.
pub struct Library {
    conn: Connection,
}

impl Library {
    /// Opens the database at `path`, creating it when missing.
    pub fn open(path: &Path) -> Result<Self> {
        let conn =
            Connection::open(path).with_context(|| format!("cannot open {}", path.display()))?;
        // The browser reads while a scan writes from its own connection.
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.busy_timeout(Duration::from_secs(5))?;
        let version: u32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        // Each step brings the database one version on.
        let steps: &[&str] = match version {
            0 => &[SCHEMA],
            1 => &[FROM_1, FROM_2, FROM_3],
            2 => &[FROM_2, FROM_3],
            3 => &[FROM_3],
            4 => &[],
            newer => anyhow::bail!(
                "{} has schema version {newer}; this clio reads version 4",
                path.display()
            ),
        };
        for step in steps {
            conn.execute_batch(&format!("BEGIN;{step}COMMIT;"))?;
        }
        let mut library = Self { conn };
        // A library from before version 4 has its copies yet to be marked.
        if (1..4).contains(&version) {
            library.mark_duplicates()?;
        }
        Ok(library)
    }

    /// The library's totals.
    pub fn stats(&self) -> Result<Stats> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*),
			        (SELECT COUNT(*) FROM (SELECT 1 FROM tracks
			                               WHERE album <> '' AND duplicate_of IS NULL
			                               GROUP BY album, album_artist)),
			        COUNT(DISTINCT NULLIF(album_artist, '')),
			        COALESCE(SUM(favorite), 0),
			        COALESCE(SUM(duration_ms), 0),
			        (SELECT COUNT(*) FROM tracks WHERE duplicate_of IS NOT NULL)
			 FROM tracks WHERE duplicate_of IS NULL",
            [],
            |row| {
                Ok(Stats {
                    tracks: count(row, 0)?,
                    albums: count(row, 1)?,
                    artists: count(row, 2)?,
                    favorites: count(row, 3)?,
                    duration_ms: count(row, 4)?,
                    duplicates: count(row, 5)?,
                })
            },
        )?)
    }

    /// Page `page` (from 0) of the tracks `filter` keeps, in library order.
    pub fn tracks(&self, filter: &Filter, page: u64) -> Result<Vec<Track>> {
        let mut sql = format!("SELECT {TRACK_COLUMNS} FROM tracks");
        let mut args = Vec::new();
        track_filter(filter, &mut sql, &mut args);
        sql.push_str(TRACK_ORDER);
        limit(page, &mut sql, &mut args);
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(params_from_iter(args), track)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// How many tracks `filter` keeps.
    pub fn count_tracks(&self, filter: &Filter) -> Result<u64> {
        let mut sql = String::from("SELECT COUNT(*) FROM tracks");
        let mut args = Vec::new();
        track_filter(filter, &mut sql, &mut args);
        Ok(self
            .conn
            .prepare_cached(&sql)?
            .query_row(params_from_iter(args), |row| count(row, 0))?)
    }

    /// The id of every track `filter` keeps, in library order: a play queue.
    pub fn track_ids(&self, filter: &Filter) -> Result<Vec<i64>> {
        let mut sql = String::from("SELECT id FROM tracks");
        let mut args = Vec::new();
        track_filter(filter, &mut sql, &mut args);
        sql.push_str(TRACK_ORDER);
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(params_from_iter(args), |row| row.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The track with `id`, if the library still has it.
    pub fn track(&self, id: i64) -> Result<Option<Track>> {
        Ok(self
            .conn
            .prepare_cached(&format!("SELECT {TRACK_COLUMNS} FROM tracks WHERE id = ?1"))?
            .query_row([id], track)
            .optional()?)
    }

    /// The files of the album `album` by `album_artist`, in library order:
    /// its tracks without those of a server.
    pub fn album_files(&self, album: &str, album_artist: &str) -> Result<Vec<Track>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {TRACK_COLUMNS} FROM tracks
			 WHERE album = ?1 AND album_artist = ?2 AND remote_id IS NULL{TRACK_ORDER}"
        ))?;
        let rows = stmt.query_map([album, album_artist], track)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// What finds the tracks the library has now. Of two tracks alike, the
    /// file is found, not the server's track.
    pub fn finder(&self) -> Result<Finder> {
        let mut stmt = self.conn.prepare_cached(
            // A copy stands for the file the listings show.
            "SELECT COALESCE(duplicate_of, id), recording_id, artist, title FROM tracks
			 ORDER BY remote_id IS NOT NULL, id",
        )?;
        let mut rows = stmt.query([])?;
        let mut finder = Finder::default();
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            if let Some(recording) = row.get::<_, Option<String>>(1)? {
                finder.recordings.entry(recording).or_insert(id);
            }
            let artist = fold(&row.get::<_, String>(2)?);
            let title = fold(&row.get::<_, String>(3)?);
            // A name without a letter or a digit tells no track from another.
            if !artist.is_empty() && !title.is_empty() {
                finder.names.entry((artist, title)).or_insert(id);
            }
        }
        Ok(finder)
    }

    /// Page `page` (from 0) of the albums whose name or artist holds `query`.
    pub fn albums(&self, query: &str, page: u64) -> Result<Vec<Album>> {
        let mut sql = String::from(
            "SELECT album, album_artist, MIN(year), COUNT(*), SUM(duration_ms) FROM tracks",
        );
        let mut args = Vec::new();
        album_filter(query, &mut sql, &mut args);
        sql.push_str(
			" GROUP BY album, album_artist ORDER BY album_artist COLLATE NOCASE, album COLLATE NOCASE",
		);
        limit(page, &mut sql, &mut args);
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(params_from_iter(args), |row| {
            Ok(Album {
                album: row.get(0)?,
                album_artist: row.get(1)?,
                year: row.get(2)?,
                tracks: count(row, 3)?,
                duration_ms: count(row, 4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// How many albums' name or artist holds `query`.
    pub fn count_albums(&self, query: &str) -> Result<u64> {
        let mut sql = String::from("SELECT COUNT(*) FROM (SELECT 1 FROM tracks");
        let mut args = Vec::new();
        album_filter(query, &mut sql, &mut args);
        sql.push_str(" GROUP BY album, album_artist)");
        Ok(self
            .conn
            .prepare_cached(&sql)?
            .query_row(params_from_iter(args), |row| count(row, 0))?)
    }

    /// Page `page` (from 0) of the album artists whose name holds `query`.
    pub fn artists(&self, query: &str, page: u64) -> Result<Vec<Artist>> {
        let mut sql = String::from(
            "SELECT album_artist, COUNT(DISTINCT NULLIF(album, '')), COUNT(*), SUM(duration_ms) FROM \
			 tracks",
        );
        let mut args = Vec::new();
        artist_filter(query, &mut sql, &mut args);
        sql.push_str(" GROUP BY album_artist ORDER BY album_artist COLLATE NOCASE");
        limit(page, &mut sql, &mut args);
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(params_from_iter(args), |row| {
            Ok(Artist {
                name: row.get(0)?,
                albums: count(row, 1)?,
                tracks: count(row, 2)?,
                duration_ms: count(row, 3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// How many album artists' name holds `query`.
    pub fn count_artists(&self, query: &str) -> Result<u64> {
        let mut sql = String::from("SELECT COUNT(DISTINCT album_artist) FROM tracks");
        let mut args = Vec::new();
        artist_filter(query, &mut sql, &mut args);
        Ok(self
            .conn
            .prepare_cached(&sql)?
            .query_row(params_from_iter(args), |row| count(row, 0))?)
    }

    /// Marks track `id` as a favorite, or not. The mark is the track's:
    /// every file of it takes it.
    pub fn set_favorite(&self, id: i64, favorite: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE tracks SET favorite = ?2
			 WHERE COALESCE(duplicate_of, id) =
			       (SELECT COALESCE(duplicate_of, id) FROM tracks WHERE id = ?1)",
            params![id, favorite],
        )?;
        Ok(())
    }

    /// The setting stored under `key`.
    pub fn setting(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM settings WHERE key = ?1", [key], |row| {
                row.get(0)
            })
            .optional()?)
    }

    /// Stores `value` under `key`.
    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
			 ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            [key, value],
        )?;
        Ok(())
    }

    /// Forgets the setting stored under `key`.
    pub fn unset_setting(&self, key: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM settings WHERE key = ?1", [key])?;
        Ok(())
    }

    /// The folders scanned so far.
    pub fn roots(&self) -> Result<Vec<PathBuf>> {
        let mut stmt = self.conn.prepare("SELECT path FROM roots ORDER BY path")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0).map(PathBuf::from))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Remembers `root` as a scanned folder.
    pub fn add_root(&self, root: &str) -> Result<()> {
        self.conn
            .execute("INSERT OR IGNORE INTO roots (path) VALUES (?1)", [root])?;
        Ok(())
    }

    /// The files the library has under `root`, by path.
    pub fn known(&self, root: &str) -> Result<HashMap<String, Known>> {
        // A prefix comparison, not LIKE: a folder name may hold `%` or `_`.
        let prefix = format!("{root}{}", std::path::MAIN_SEPARATOR);
        let mut stmt = self.conn.prepare(
            "SELECT path, id, mtime, size FROM tracks WHERE substr(path, 1, length(?1)) = ?1",
        )?;
        let rows = stmt.query_map([prefix], |row| {
            Ok((
                row.get(0)?,
                Known {
                    id: row.get(1)?,
                    mtime: row.get(2)?,
                    size: row.get(3)?,
                },
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The tracks the library has from a server, whose paths begin with
    /// `prefix`: their ids here, by their ids there.
    pub fn known_remote(&self, prefix: &str) -> Result<HashMap<String, i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT remote_id, id FROM tracks
			 WHERE remote_id IS NOT NULL AND substr(path, 1, length(?1)) = ?1",
        )?;
        let rows = stmt.query_map([prefix], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Writes a batch of scanned tracks in one transaction: new paths are
    /// added, known ones get their scanned columns replaced.
    pub fn store(&mut self, batch: &[Scanned]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
				"INSERT INTO tracks (path, mtime, size, title, artist, album, album_artist, genre, year,
				                     track_no, disc_no, duration_ms, format, bitrate_kbps, sample_rate,
				                     remote_id, recording_id, favorite)
				 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
				         COALESCE(?18, 0))
				 ON CONFLICT (path) DO UPDATE SET
					mtime = excluded.mtime, size = excluded.size, title = excluded.title,
					artist = excluded.artist, album = excluded.album,
					album_artist = excluded.album_artist, genre = excluded.genre, year = excluded.year,
					track_no = excluded.track_no, disc_no = excluded.disc_no,
					duration_ms = excluded.duration_ms, format = excluded.format,
					bitrate_kbps = excluded.bitrate_kbps, sample_rate = excluded.sample_rate,
					remote_id = excluded.remote_id, recording_id = excluded.recording_id,
					favorite = COALESCE(?18, favorite)",
			)?;
            for s in batch {
                stmt.execute(params![
                    s.path,
                    s.mtime,
                    s.size,
                    s.title,
                    s.artist,
                    s.album,
                    s.album_artist,
                    s.genre,
                    s.year,
                    s.track_no,
                    s.disc_no,
                    i64::try_from(s.duration_ms)?,
                    s.format,
                    s.bitrate_kbps,
                    s.sample_rate,
                    s.remote_id,
                    s.recording_id,
                    s.favorite,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Forgets the tracks `ids`: their files, or their server's items, are
    /// gone. The copies of a forgotten file are no longer left out.
    pub fn forget(&mut self, ids: &[i64]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut delete = tx.prepare_cached("DELETE FROM tracks WHERE id = ?1")?;
            let mut show =
                tx.prepare_cached("UPDATE tracks SET duplicate_of = NULL WHERE duplicate_of = ?1")?;
            for id in ids {
                delete.execute([id])?;
                show.execute([id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Marks the files the library has more than once. Files are one track
    /// when their artists, titles and albums read the same, whatever their
    /// case and punctuation, their lengths are within [`SAME_LENGTH_MS`],
    /// and neither their track nor their disc numbers say otherwise. A file
    /// without an artist or a title is no copy: there is too little to know
    /// it by. A server's track is never one either.
    ///
    /// The listings show one file of a track: a favorite before the others,
    /// then the one of the highest bitrate, then the first by path. The
    /// others are its copies, and take its favorite mark, so that the mark
    /// outlives the file.
    pub fn mark_duplicates(&mut self) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            // The file to show of a track comes before its copies.
            let mut stmt = tx.prepare_cached(
                "SELECT id, artist, title, album, duration_ms, track_no, disc_no, duplicate_of
				 FROM tracks WHERE remote_id IS NULL
				 ORDER BY favorite DESC, bitrate_kbps DESC, path",
            )?;
            let mut rows = stmt.query([])?;
            // The files shown so far, by their names.
            let mut shown: HashMap<[String; 3], Vec<Numbers>> = HashMap::new();
            let mut changed: Vec<(i64, Option<i64>)> = Vec::new();
            while let Some(row) = rows.next()? {
                let name = |at| row.get::<_, String>(at).map(|name| fold(&name));
                let names = [name(1)?, name(2)?, name(3)?];
                let file = Numbers {
                    id: row.get(0)?,
                    duration_ms: count(row, 4)?,
                    track_no: row.get(5)?,
                    disc_no: row.get(6)?,
                };
                let (id, was) = (file.id, row.get::<_, Option<i64>>(7)?);
                let copy_of = if names[0].is_empty() || names[1].is_empty() {
                    None
                } else {
                    let shown = shown.entry(names).or_default();
                    let first = shown.iter().find(|other| other.same(&file));
                    let copy_of = first.map(|other| other.id);
                    if copy_of.is_none() {
                        shown.push(file);
                    }
                    copy_of
                };
                if copy_of != was {
                    changed.push((id, copy_of));
                }
            }
            let mut mark =
                tx.prepare_cached("UPDATE tracks SET duplicate_of = ?2 WHERE id = ?1")?;
            for (id, copy_of) in changed {
                mark.execute(params![id, copy_of])?;
            }
        }
        tx.execute(
            "UPDATE tracks SET favorite =
				(SELECT shown.favorite FROM tracks shown WHERE shown.id = tracks.duplicate_of)
			 WHERE duplicate_of IS NOT NULL",
            [],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The files the listings leave out, by the file shown in their place.
    pub fn duplicates(&self) -> Result<Vec<Duplicate>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT shown.artist, shown.title, shown.path, copy.path, copy.size
			 FROM tracks copy JOIN tracks shown ON shown.id = copy.duplicate_of
			 ORDER BY shown.path, copy.path",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(Duplicate {
                artist: row.get(0)?,
                title: row.get(1)?,
                shown: row.get(2)?,
                path: row.get(3)?,
                size: count(row, 4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Records `listen`, to be sent to each of `services`.
    pub fn add_listen(&mut self, listen: &Listen, services: &[&str]) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            &format!("INSERT INTO listens ({LISTEN_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"),
            params![
                i64::try_from(listen.listened_at)?,
                listen.title,
                listen.artist,
                listen.album,
                listen.track_no,
                i64::try_from(listen.duration_ms)?,
                listen.recording_id,
            ],
        )?;
        let id = tx.last_insert_rowid();
        for service in services {
            tx.execute(
                "INSERT INTO unsent (service, listen) VALUES (?1, ?2)",
                params![service, id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The `limit` oldest listens `service` has yet to get, with their ids.
    pub fn unsent(&self, service: &str, limit: usize) -> Result<Vec<(i64, Listen)>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT id, {LISTEN_COLUMNS} FROM listens
			 WHERE id IN (SELECT listen FROM unsent WHERE service = ?1)
			 ORDER BY listened_at, id LIMIT ?2"
        ))?;
        let rows = stmt.query_map(params![service, i64::try_from(limit)?], |row| {
            Ok((row.get(0)?, listen(row, 1)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Notes that `service` has the listens `ids`.
    pub fn sent(&mut self, service: &str, ids: &[i64]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut stmt =
                tx.prepare_cached("DELETE FROM unsent WHERE service = ?1 AND listen = ?2")?;
            for id in ids {
                stmt.execute(params![service, id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Forgets what `service` has yet to get.
    pub fn forget_unsent(&self, service: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM unsent WHERE service = ?1", [service])?;
        Ok(())
    }

    /// How many listens each service has yet to get; a service that has
    /// them all is left out.
    pub fn waiting(&self) -> Result<Vec<(String, u64)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT service, COUNT(*) FROM unsent GROUP BY service ORDER BY service",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, count(row, 1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The `limit` latest listens, the newest first.
    pub fn listens(&self, limit: usize) -> Result<Vec<Logged>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT strftime('%Y-%m-%d %H:%M', listened_at, 'unixepoch', 'localtime'),
			        COALESCE((SELECT group_concat(service, ', ' ORDER BY service)
			                  FROM unsent WHERE listen = listens.id), ''),
			        {LISTEN_COLUMNS}
			 FROM listens ORDER BY listened_at DESC, id DESC LIMIT ?1"
        ))?;
        let rows = stmt.query_map([i64::try_from(limit)?], |row| {
            Ok(Logged {
                at: row.get(0)?,
                waiting: row.get(1)?,
                listen: listen(row, 2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

/// A non-negative integer column.
fn count(row: &Row, at: usize) -> rusqlite::Result<u64> {
    let n: i64 = row.get(at)?;
    Ok(n.max(0).cast_unsigned())
}

/// `text` as names are compared: its letters and digits in lower case, so
/// that `Don’t Stop` and `don't stop` read the same.
fn fold(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// A [`Listen`] from the [`LISTEN_COLUMNS`] of a row, the first of them at
/// `from`.
fn listen(row: &Row, from: usize) -> rusqlite::Result<Listen> {
    Ok(Listen {
        listened_at: count(row, from)?,
        title: row.get(from + 1)?,
        artist: row.get(from + 2)?,
        album: row.get(from + 3)?,
        track_no: row.get(from + 4)?,
        duration_ms: count(row, from + 5)?,
        recording_id: row.get(from + 6)?,
    })
}

/// A [`Track`] from a row of [`TRACK_COLUMNS`].
fn track(row: &Row) -> rusqlite::Result<Track> {
    Ok(Track {
        id: row.get(0)?,
        path: row.get(1)?,
        title: row.get(2)?,
        artist: row.get(3)?,
        album: row.get(4)?,
        genre: row.get(5)?,
        year: row.get(6)?,
        track_no: row.get(7)?,
        disc_no: row.get(8)?,
        duration_ms: count(row, 9)?,
        format: row.get(10)?,
        bitrate_kbps: row.get(11)?,
        sample_rate: row.get(12)?,
        favorite: row.get(13)?,
        remote_id: row.get(14)?,
        album_artist: row.get(15)?,
        recording_id: row.get(16)?,
        copy_of: row.get(17)?,
    })
}

/// The LIKE pattern that finds `query` anywhere, or `None` for a blank query.
fn pattern(query: &str) -> Option<Value> {
    let query = query.trim();
    if query.is_empty() {
        return None;
    }
    let mut like = String::with_capacity(query.len() + 2);
    like.push('%');
    for c in query.chars() {
        if matches!(c, '%' | '_' | '\\') {
            like.push('\\');
        }
        like.push(c);
    }
    like.push('%');
    Some(Value::Text(like))
}

/// Appends the WHERE clause of `filter` and its arguments.
fn track_filter(filter: &Filter, sql: &mut String, args: &mut Vec<Value>) {
    sql.push_str(match filter.pick {
        Pick::All => " WHERE duplicate_of IS NULL",
        Pick::Favorites => " WHERE duplicate_of IS NULL AND favorite",
        Pick::Duplicates => " WHERE duplicate_of IS NOT NULL",
    });
    if let Some(like) = pattern(filter.query) {
        args.push(like);
        let n = args.len();
        let _ = write!(
            sql,
            " AND (title LIKE ?{n} ESCAPE '\\' OR artist LIKE ?{n} ESCAPE '\\' OR album LIKE ?{n} \
			 ESCAPE '\\')"
        );
    }
    match filter.scope {
        Some(Scope::Album {
            album,
            album_artist,
        }) => {
            args.push(Value::Text(album.clone()));
            args.push(Value::Text(album_artist.clone()));
            let n = args.len();
            let _ = write!(sql, " AND album = ?{} AND album_artist = ?{n}", n - 1);
        }
        Some(Scope::Artist(name)) => {
            args.push(Value::Text(name.clone()));
            let _ = write!(sql, " AND album_artist = ?{}", args.len());
        }
        None => {}
    }
}

/// Appends the WHERE clause of an albums listing and its arguments.
fn album_filter(query: &str, sql: &mut String, args: &mut Vec<Value>) {
    sql.push_str(" WHERE album <> '' AND duplicate_of IS NULL");
    if let Some(like) = pattern(query) {
        args.push(like);
        let n = args.len();
        let _ = write!(
            sql,
            " AND (album LIKE ?{n} ESCAPE '\\' OR album_artist LIKE ?{n} ESCAPE '\\')"
        );
    }
}

/// Appends the WHERE clause of an artists listing and its arguments.
fn artist_filter(query: &str, sql: &mut String, args: &mut Vec<Value>) {
    sql.push_str(" WHERE album_artist <> '' AND duplicate_of IS NULL");
    if let Some(like) = pattern(query) {
        args.push(like);
        let _ = write!(sql, " AND album_artist LIKE ?{} ESCAPE '\\'", args.len());
    }
}

/// Appends the LIMIT clause of page `page` and its arguments.
fn limit(page: u64, sql: &mut String, args: &mut Vec<Value>) {
    args.push(Value::Integer(PAGE.cast_signed()));
    args.push(Value::Integer(page.saturating_mul(PAGE).cast_signed()));
    let n = args.len();
    let _ = write!(sql, " LIMIT ?{} OFFSET ?{n}", n - 1);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file by `artist` called `title`, 200 seconds long.
    fn file(path: &str, artist: &str, title: &str) -> Scanned {
        Scanned {
            path: path.to_owned(),
            mtime: 0,
            size: 0,
            title: title.to_owned(),
            artist: artist.to_owned(),
            album: String::new(),
            album_artist: artist.to_owned(),
            genre: String::new(),
            year: None,
            track_no: None,
            disc_no: None,
            duration_ms: 200_000,
            format: "MP3",
            bitrate_kbps: None,
            sample_rate: None,
            remote_id: None,
            recording_id: None,
            favorite: None,
        }
    }

    /// A library of `files`, their ids counted from 1, with the copies
    /// among them marked.
    fn library(files: Vec<Scanned>) -> Library {
        let mut library = Library::open(Path::new(":memory:")).unwrap();
        library.store(&files).unwrap();
        library.mark_duplicates().unwrap();
        library
    }

    /// The paths of the tracks `pick` lists.
    fn listed(library: &Library, pick: Pick) -> Vec<String> {
        let filter = Filter {
            pick,
            ..Filter::default()
        };
        let tracks = library.tracks(&filter, 0).unwrap();
        tracks.into_iter().map(|track| track.path).collect()
    }

    #[test]
    fn a_recording_is_found_by_its_id_and_else_by_its_artist_and_title() {
        let library = library(vec![
            file("/1.mp3", "The Sword", "Barael's Blade"),
            Scanned {
                recording_id: Some("id-of-xanadu".to_owned()),
                ..file("/2.mp3", "Rush", "Xanadu (live)")
            },
            file("/3.mp3", "Rush", "Xanadu"),
        ]);
        let finder = library.finder().unwrap();
        assert_eq!(finder.find("id-of-xanadu", "Rush", "Xanadu"), Some(2));
        assert_eq!(finder.find("another", "Rush", "Xanadu"), Some(3));
        assert_eq!(
            finder.find("another", "the sword", "Barael’s Blade"),
            Some(1)
        );
        assert_eq!(finder.find("another", "Rush", "Limelight"), None);
    }

    #[test]
    fn of_two_tracks_alike_the_file_is_found() {
        let library = library(vec![
            Scanned {
                remote_id: Some("there".to_owned()),
                ..file("https://server/1", "Air", "Alone in Kyoto")
            },
            file("/2.mp3", "Air", "Alone in Kyoto"),
        ]);
        let finder = library.finder().unwrap();
        assert_eq!(finder.find("another", "Air", "Alone in Kyoto"), Some(2));
    }

    #[test]
    fn a_title_without_a_letter_or_a_digit_finds_nothing() {
        let library = library(vec![file("/1.mp3", "Sigur Rós", "( )")]);
        let finder = library.finder().unwrap();
        assert_eq!(finder.find("another", "Sigur Rós", "…"), None);
    }

    #[test]
    fn a_track_the_library_has_twice_is_listed_once() {
        let library = library(vec![
            Scanned {
                bitrate_kbps: Some(128),
                ..file("/a/1.mp3", "Yes", "Don’t Stop")
            },
            Scanned {
                bitrate_kbps: Some(320),
                duration_ms: 201_500,
                ..file("/b/1.mp3", "YES", "don't stop")
            },
            file("/b/2.mp3", "Yes", "Roundabout"),
        ]);
        assert_eq!(listed(&library, Pick::All), ["/b/1.mp3", "/b/2.mp3"]);
        assert_eq!(listed(&library, Pick::Duplicates), ["/a/1.mp3"]);
        let stats = library.stats().unwrap();
        assert_eq!((stats.tracks, stats.duplicates), (2, 1));
        let copies = library.duplicates().unwrap();
        assert_eq!((copies.len(), copies[0].shown.as_str()), (1, "/b/1.mp3"));
    }

    #[test]
    fn files_that_only_share_their_names_are_both_listed() {
        let library = library(vec![
            file("/1.mp3", "Yes", "Intro"),
            // Too long to be the same track,
            Scanned {
                duration_ms: 203_000,
                ..file("/2.mp3", "Yes", "Intro")
            },
            // and on another album.
            Scanned {
                album: "Live".to_owned(),
                ..file("/3.mp3", "Yes", "Intro")
            },
            // Two tracks of one album,
            Scanned {
                track_no: Some(1),
                ..file("/4.mp3", "Yes", "Interlude")
            },
            Scanned {
                track_no: Some(9),
                ..file("/5.mp3", "Yes", "Interlude")
            },
            // and two files that name no artist.
            file("/6.mp3", "", "Track 1"),
            file("/7.mp3", "", "Track 1"),
        ]);
        assert_eq!(library.stats().unwrap().duplicates, 0);
    }

    #[test]
    fn a_favorite_mark_outlives_the_file_that_showed_it() {
        let mut library = library(vec![
            file("/a.mp3", "Yes", "Roundabout"),
            Scanned {
                favorite: Some(true),
                ..file("/b.mp3", "Yes", "Roundabout")
            },
        ]);
        assert_eq!(listed(&library, Pick::Favorites), ["/b.mp3"]);
        library.forget(&[2]).unwrap();
        assert_eq!(listed(&library, Pick::Favorites), ["/a.mp3"]);
    }

    #[test]
    fn unmarking_a_track_unmarks_its_copies() {
        let mut library = library(vec![
            file("/a.mp3", "Yes", "Roundabout"),
            Scanned {
                favorite: Some(true),
                ..file("/b.mp3", "Yes", "Roundabout")
            },
        ]);
        library.set_favorite(2, false).unwrap();
        // No copy is left with the mark to bring it back at the next scan.
        library.mark_duplicates().unwrap();
        assert!(listed(&library, Pick::Favorites).is_empty());
        assert_eq!(listed(&library, Pick::All), ["/a.mp3"]);
    }
}
