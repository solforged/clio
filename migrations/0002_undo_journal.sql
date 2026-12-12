-- Clio schema v2: transactional undo journal for organize, retag, attr, and import batches.

CREATE TABLE undo_batches (
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL,
    summary TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    undone_at INTEGER
);

CREATE TABLE undo_ops (
    id INTEGER PRIMARY KEY,
    batch_id INTEGER NOT NULL REFERENCES undo_batches(id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    op_kind TEXT NOT NULL,
    payload_json TEXT NOT NULL
);

CREATE INDEX idx_undo_ops_batch_seq ON undo_ops(batch_id, seq);
CREATE INDEX idx_undo_batches_active ON undo_batches(undone_at, id);
