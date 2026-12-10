-- Matchwise M14 phase 2: autonomous intake. Profiles arrive with no human step from three sources that share one
-- durable queue: messages staff forward to the staff bot, live posts in an allowlisted channel, and a one-off
-- import of a Telegram Desktop export.
--
-- A row is one bundle: the text and photos that belong to one person. `source_key` makes the same post idempotent
-- across a live post, a forward of it and the export. `text_hash` is the normalized text, so the same person pasted
-- twice is not created twice.
CREATE TABLE IF NOT EXISTS mm_intake_queue (
    id                 INTEGER PRIMARY KEY AUTOINCREMENT,
    org_id             TEXT NOT NULL DEFAULT 'default',
    source_kind        TEXT NOT NULL,                    -- forward | channel | export
    source_key         TEXT NOT NULL,
    chat_id            INTEGER,
    text               TEXT NOT NULL DEFAULT '',
    text_hash          TEXT,
    photos             TEXT NOT NULL DEFAULT '[]',       -- JSON array: file_id (live) or absolute path (export)
    status             TEXT NOT NULL DEFAULT 'collecting', -- collecting | queued | processing | done | failed | orphan | duplicate
    profile_id         TEXT,
    attempts           INTEGER NOT NULL DEFAULT 0,
    error              TEXT,
    first_at           INTEGER NOT NULL,                 -- unix seconds of the first unit's post date
    last_at            INTEGER NOT NULL,                 -- unix seconds of the last unit's post date
    next_attempt_at    INTEGER NOT NULL DEFAULT 0,       -- unix seconds; a failed row waits before it is retried
    receipt_message_id INTEGER,
    created_at         TEXT NOT NULL,
    updated_at         TEXT NOT NULL,
    UNIQUE (org_id, source_key)
);
CREATE INDEX IF NOT EXISTS idx_mm_intake_queue_status ON mm_intake_queue (org_id, status, first_at, id);
CREATE INDEX IF NOT EXISTS idx_mm_intake_queue_hash ON mm_intake_queue (org_id, text_hash);

-- A phone number that already belongs to another profile. Both profiles stay active; this only flags the pair for
-- the operator to resolve.
CREATE TABLE IF NOT EXISTS mm_duplicate_flags (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    org_id           TEXT NOT NULL DEFAULT 'default',
    profile_id       TEXT NOT NULL,
    other_profile_id TEXT NOT NULL,
    reason           TEXT NOT NULL,
    created_at       TEXT NOT NULL,
    resolved_at      TEXT
);
CREATE INDEX IF NOT EXISTS idx_mm_duplicate_flags_open ON mm_duplicate_flags (org_id, resolved_at, profile_id);
