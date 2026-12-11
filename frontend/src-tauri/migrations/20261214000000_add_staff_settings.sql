-- Matchwise M14 phase 5: bot-editable settings and a database-held AI key.
--
-- `mm_settings_overrides` is a small override layer on top of `matchwise.toml`. The file supplies the defaults and
-- a bot save writes one JSON value here; boot and reload merge the two so a reload never drops what the bot changed.
-- Only the keys in `runtime::overrides::KEYS` are honoured; anything else is ignored.
CREATE TABLE IF NOT EXISTS mm_settings_overrides (
    key            TEXT PRIMARY KEY,
    value          TEXT NOT NULL,          -- JSON
    updated_at     TEXT NOT NULL,
    staff_chat_id  INTEGER
);

-- Secrets that must live in the encrypted database rather than the OS keyring. The AI key takes precedence over
-- MATCHWISE_AI_API_KEY; clearing the row falls back to the environment.
CREATE TABLE IF NOT EXISTS mm_secrets (
    name        TEXT PRIMARY KEY,
    value       TEXT NOT NULL,
    updated_at  TEXT NOT NULL
);
