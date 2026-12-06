-- Idempotent update handling: an update is claimed before its handler runs and marked done after. A restart in
-- between replays a claimed update a bounded number of times; a finished one is never handled twice.
CREATE TABLE IF NOT EXISTS mm_telegram_updates (
    update_id  INTEGER PRIMARY KEY,
    state      TEXT NOT NULL,          -- claimed | done | poison
    attempts   INTEGER NOT NULL DEFAULT 1,
    at         TEXT NOT NULL
);
