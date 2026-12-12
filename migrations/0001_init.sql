-- Clio schema v1: releases, works, tracks, credits, flexible attributes, and FTS5 search.

CREATE TABLE releases (
    id INTEGER PRIMARY KEY,
    release_key TEXT NOT NULL UNIQUE,
    title TEXT NOT NULL,
    title_folded TEXT NOT NULL,
    album_artist TEXT NOT NULL,
    album_artist_folded TEXT NOT NULL,
    year INTEGER,
    original_year INTEGER,
    idiom TEXT NOT NULL DEFAULT 'album',
    label TEXT,
    label_folded TEXT,
    catalog_number TEXT,
    mb_release_id TEXT,
    mb_release_group_id TEXT,
    provenance_source TEXT NOT NULL DEFAULT 'local',
    provenance_confidence REAL,
    art_path TEXT,
    added_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE works (
    id INTEGER PRIMARY KEY,
    work_key TEXT NOT NULL UNIQUE,
    title TEXT NOT NULL,
    title_folded TEXT NOT NULL,
    composer TEXT,
    mb_work_id TEXT
);

CREATE TABLE tracks (
    id INTEGER PRIMARY KEY,
    release_id INTEGER NOT NULL REFERENCES releases(id) ON DELETE CASCADE,
    work_id INTEGER REFERENCES works(id) ON DELETE SET NULL,
    rel_path TEXT NOT NULL UNIQUE,
    size_bytes INTEGER NOT NULL,
    mtime_secs INTEGER NOT NULL,
    head_hash TEXT NOT NULL,
    title TEXT NOT NULL,
    title_folded TEXT NOT NULL,
    artist TEXT NOT NULL,
    artist_folded TEXT NOT NULL,
    album_artist TEXT NOT NULL,
    album_artist_folded TEXT NOT NULL,
    album TEXT NOT NULL,
    album_folded TEXT NOT NULL,
    genre TEXT,
    genre_folded TEXT,
    disc_number INTEGER,
    disc_total INTEGER,
    track_number INTEGER,
    track_total INTEGER,
    movement TEXT,
    movement_folded TEXT,
    movement_number INTEGER,
    year INTEGER,
    length_ms INTEGER NOT NULL,
    format TEXT NOT NULL,
    lossless INTEGER NOT NULL,
    sample_rate INTEGER,
    bit_depth INTEGER,
    channels INTEGER,
    bitrate_kbps INTEGER,
    isrc TEXT,
    mb_recording_id TEXT,
    mb_track_id TEXT,
    acoustid_id TEXT,
    provenance_source TEXT NOT NULL DEFAULT 'local',
    provenance_confidence REAL,
    missing INTEGER NOT NULL DEFAULT 0,
    added_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE credits (
    id INTEGER PRIMARY KEY,
    track_id INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
    role TEXT NOT NULL,
    name TEXT NOT NULL,
    name_folded TEXT NOT NULL,
    instrument TEXT,
    instrument_folded TEXT,
    mb_artist_id TEXT
);

CREATE TABLE track_attrs (
    track_id INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
    key TEXT NOT NULL,
    value TEXT NOT NULL,
    value_folded TEXT NOT NULL,
    PRIMARY KEY (track_id, key)
);

CREATE TABLE release_attrs (
    release_id INTEGER NOT NULL REFERENCES releases(id) ON DELETE CASCADE,
    key TEXT NOT NULL,
    value TEXT NOT NULL,
    value_folded TEXT NOT NULL,
    PRIMARY KEY (release_id, key)
);

CREATE VIRTUAL TABLE tracks_fts USING fts5(
    title,
    artist,
    album_artist,
    album,
    work,
    credits,
    genre,
    label,
    tokenize = 'unicode61 remove_diacritics 2'
);

CREATE INDEX idx_releases_idiom ON releases(idiom);
CREATE INDEX idx_releases_year ON releases(year);
CREATE INDEX idx_tracks_release_id ON tracks(release_id);
CREATE INDEX idx_tracks_work_id ON tracks(work_id);
CREATE INDEX idx_tracks_hash_size ON tracks(head_hash, size_bytes);
CREATE INDEX idx_tracks_missing ON tracks(missing);
CREATE INDEX idx_tracks_format ON tracks(format);
CREATE INDEX idx_tracks_year ON tracks(year);
CREATE INDEX idx_tracks_added_at ON tracks(added_at);
CREATE INDEX idx_credits_track_id ON credits(track_id);
CREATE INDEX idx_credits_role_name ON credits(role, name_folded);
CREATE INDEX idx_track_attrs_key_val ON track_attrs(key, value_folded);
CREATE INDEX idx_release_attrs_key_val ON release_attrs(key, value_folded);
