-- Matchwise M14 phase 1: a second, staff-facing bot that runs next to the candidate bot.
--
-- This is a pre-release rebuild: no released data exists, so the shared tables that gained a `bot` column are
-- dropped and recreated rather than migrated in place. The candidate bot keeps its data shape; a staff row
-- carries its own chat instead of a profile.

-- The idempotent update ledger is now per bot: the same Telegram update_id can arrive from both bots.
DROP TABLE IF EXISTS mm_telegram_updates;
CREATE TABLE mm_telegram_updates (
    bot        TEXT NOT NULL DEFAULT 'candidate',   -- candidate | staff
    update_id  INTEGER NOT NULL,
    state      TEXT NOT NULL,                        -- claimed | done | poison
    attempts   INTEGER NOT NULL DEFAULT 1,
    at         TEXT NOT NULL,
    PRIMARY KEY (bot, update_id)
);

-- The outbox carries messages for either bot. A candidate row has a profile (cascaded on delete); a staff row
-- has a chat and no profile.
DROP TABLE IF EXISTS mm_outbox;
CREATE TABLE mm_outbox (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    bot              TEXT NOT NULL DEFAULT 'candidate',   -- candidate | staff
    profile_id       TEXT REFERENCES mm_profiles(id) ON DELETE CASCADE,
    chat_id          INTEGER,
    kind             TEXT NOT NULL,
    text             TEXT NOT NULL,
    keyboard         TEXT,
    match_id         TEXT,
    status           TEXT NOT NULL DEFAULT 'pending',     -- pending | sent | failed | cancelled
    attempts         INTEGER NOT NULL DEFAULT 0,
    next_attempt_at  TEXT NOT NULL,
    created_at       TEXT NOT NULL,
    sent_at          TEXT,
    last_error       TEXT,
    actor            TEXT NOT NULL DEFAULT 'system',
    media            TEXT,
    media_sent_at    TEXT,
    CHECK ((bot = 'candidate' AND profile_id IS NOT NULL) OR (bot = 'staff' AND chat_id IS NOT NULL))
);
CREATE INDEX IF NOT EXISTS idx_mm_outbox_due ON mm_outbox (bot, status, next_attempt_at);
CREATE INDEX IF NOT EXISTS idx_mm_outbox_profile ON mm_outbox (profile_id, kind);

-- Dropping mm_outbox carried its follow-up receipt trigger away with it; recreate it so the reminder caps and
-- spacing still see every admitted reminder.
CREATE TRIGGER mm_reminder_history_admission AFTER INSERT ON mm_outbox
WHEN NEW.kind IN ('introduction','interest_buttons','intro_reminder','profile_reminder')
BEGIN
    INSERT INTO mm_reminder_history VALUES (NEW.id, NEW.profile_id, NEW.match_id, NEW.kind, NEW.created_at);
END;

-- Operator actions taken from the staff bot record which staff chat ran them. Never free text.
ALTER TABLE mm_audit_log ADD COLUMN staff_chat_id INTEGER;

-- Per-chat state for the staff bot: locale, home menu, conversation state.
CREATE TABLE IF NOT EXISTS mm_staff_state (
    chat_id          INTEGER PRIMARY KEY,
    locale           TEXT NOT NULL DEFAULT 'fa',
    state            TEXT,
    menu_message_id  INTEGER,
    updated_at       TEXT NOT NULL
);

-- One-time tokens the staff bot handed out (for example a preview link).
CREATE TABLE IF NOT EXISTS mm_staff_handles (
    token       TEXT PRIMARY KEY,
    kind        TEXT NOT NULL,
    target_id   TEXT,
    chat_id     INTEGER,
    created_at  TEXT NOT NULL
);

-- Short-lived notices the staff bot posted and should later delete.
CREATE TABLE IF NOT EXISTS mm_staff_ephemeral (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    chat_id       INTEGER NOT NULL,
    message_id    INTEGER NOT NULL,
    delete_after  TEXT NOT NULL
);

-- Long-running staff jobs (for example an ops action in progress) with a progress line.
CREATE TABLE IF NOT EXISTS mm_staff_jobs (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    chat_id     INTEGER NOT NULL,
    kind        TEXT NOT NULL,
    status      TEXT NOT NULL DEFAULT 'pending',
    progress    TEXT,
    message_id  INTEGER,
    created_at  TEXT NOT NULL,
    updated_at  TEXT NOT NULL
);
