-- Clio schema v4: persisted playback queue/resume state and local play log.

CREATE TABLE playback_state (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    queue_json TEXT NOT NULL,
    cursor INTEGER,
    position_ms INTEGER NOT NULL DEFAULT 0,
    volume REAL NOT NULL DEFAULT 1.0,
    repeat_mode TEXT NOT NULL DEFAULT 'off',
    updated_at INTEGER NOT NULL
);

CREATE TABLE listens (
    id INTEGER PRIMARY KEY,
    track_id INTEGER REFERENCES tracks(id) ON DELETE SET NULL,
    rel_path TEXT NOT NULL,
    title TEXT NOT NULL,
    artist TEXT NOT NULL,
    album TEXT NOT NULL,
    started_at INTEGER NOT NULL,
    played_ms INTEGER NOT NULL DEFAULT 0,
    completed INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX idx_listens_started_at ON listens(started_at DESC);
CREATE INDEX idx_listens_track_id ON listens(track_id);
