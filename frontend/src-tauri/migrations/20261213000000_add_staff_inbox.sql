-- Matchwise M14 phase 4: staff matching, lifecycle and inbox.
--
-- Two tables back the new staff surfaces. `mm_invite_needed` records an introduction the staff bot had to hold
-- because one side has no Telegram link yet; a unique partial index keeps at most one open row per pair.
-- `mm_staff_inbox_events` is a durable fan-out queue: the candidate side writes an event, and the headless daemon
-- pushes it to every current staff member, so the candidate side never needs to know the staff list.

CREATE TABLE IF NOT EXISTS mm_invite_needed (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    org_id      TEXT NOT NULL DEFAULT 'default',
    profile_id  TEXT NOT NULL REFERENCES mm_profiles(id) ON DELETE CASCADE,
    match_id    TEXT NOT NULL REFERENCES mm_matches(id) ON DELETE CASCADE,
    created_at  TEXT NOT NULL,
    resolved_at TEXT
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_mm_invite_needed_open
    ON mm_invite_needed (profile_id, match_id) WHERE resolved_at IS NULL;
CREATE INDEX IF NOT EXISTS idx_mm_invite_needed_profile
    ON mm_invite_needed (org_id, profile_id, resolved_at);

CREATE TABLE IF NOT EXISTS mm_staff_inbox_events (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    org_id      TEXT NOT NULL DEFAULT 'default',
    kind        TEXT NOT NULL,                 -- message | data_request | invite_needed | duplicate
    profile_id  TEXT NOT NULL,
    ref_id      TEXT,
    created_at  TEXT NOT NULL,
    pushed_at   TEXT
);
CREATE INDEX IF NOT EXISTS idx_mm_staff_inbox_unpushed
    ON mm_staff_inbox_events (pushed_at, id);
