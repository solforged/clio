-- Clio schema v3: persistent non-blocking import review queue.

CREATE TABLE review_queue (
    id INTEGER PRIMARY KEY,
    source_dir TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    reason TEXT NOT NULL,
    best_score REAL,
    payload_json TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE INDEX idx_review_queue_status ON review_queue(status, id);
