-- Matchwise M14 phase 6: a farewell notice survives the erasure of the profile it belongs to.
--
-- When a person's data is deleted, the linked chat still needs one last message saying it is gone. That message
-- cannot ride the normal outbox (a candidate row is deleted with its profile), so it is queued here first and the
-- candidate outbox loop sends and then removes it. It holds no profile data: only the chat, the language and a
-- failure count.
CREATE TABLE IF NOT EXISTS mm_candidate_farewells (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    chat_id    INTEGER NOT NULL,
    locale     TEXT NOT NULL DEFAULT 'en',
    attempts   INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL
);
