-- Matchwise M13 phase 3: self-service candidate intake. A chat without an invitation can register itself; the
-- wizard survives a restart, and an unfinished registration is reminded and then archived. Everything belongs to
-- the draft profile and is deleted with it.
CREATE TABLE IF NOT EXISTS mm_registrations (
    chat_id           INTEGER PRIMARY KEY,
    telegram_user_id  INTEGER NOT NULL,
    username          TEXT,
    profile_id        TEXT NOT NULL REFERENCES mm_profiles(id) ON DELETE CASCADE,
    state             TEXT NOT NULL,          -- awaiting_language | awaiting_challenge | awaiting_consent | collecting | complete | abandoned
    locale            TEXT NOT NULL DEFAULT 'en',
    challenge         TEXT,
    started_at        TEXT NOT NULL,
    updated_at        TEXT NOT NULL,
    completed_at      TEXT,
    archived_at       TEXT
);
CREATE INDEX IF NOT EXISTS idx_mm_registrations_state ON mm_registrations (state, updated_at);
CREATE INDEX IF NOT EXISTS idx_mm_registrations_started ON mm_registrations (started_at);

-- Rate limiting for open registration: one row per chat start or message. Only the last hour is ever read.
CREATE TABLE IF NOT EXISTS mm_registration_events (
    chat_id  INTEGER NOT NULL,
    kind     TEXT NOT NULL,                   -- start | message
    at       TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_mm_registration_events ON mm_registration_events (kind, at);
