CREATE TABLE mm_match_chats (
    match_id TEXT PRIMARY KEY REFERENCES mm_matches(id) ON DELETE CASCADE,
    window_until INTEGER NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('open', 'awaiting_payment', 'shared', 'ended')),
    a_paid_at TEXT,
    a_paid_by INTEGER,
    b_paid_at TEXT,
    b_paid_by INTEGER,
    extended_count INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL
);
CREATE INDEX mm_match_chats_due ON mm_match_chats(status, window_until);

CREATE TABLE mm_match_chat_messages (
    id INTEGER PRIMARY KEY,
    match_id TEXT NOT NULL REFERENCES mm_match_chats(match_id) ON DELETE CASCADE,
    from_profile TEXT NOT NULL REFERENCES mm_profiles(id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK (kind IN ('text', 'voice', 'photo')),
    text TEXT,
    file_id TEXT,
    blocked INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL
);
CREATE INDEX mm_match_chat_transcript ON mm_match_chat_messages(match_id, id);

ALTER TABLE mm_matches ADD COLUMN agent_outcome_evidenced INTEGER NOT NULL DEFAULT 0;
