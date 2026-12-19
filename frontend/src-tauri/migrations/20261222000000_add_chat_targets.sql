CREATE TABLE mm_telegram_chat_targets (
    chat_id INTEGER PRIMARY KEY REFERENCES mm_telegram_links(chat_id) ON DELETE CASCADE,
    match_id TEXT REFERENCES mm_match_chats(match_id) ON DELETE CASCADE,
    pending TEXT,
    updated_at TEXT NOT NULL
);

CREATE TABLE mm_match_chat_deliveries (
    chat_id INTEGER NOT NULL REFERENCES mm_telegram_links(chat_id) ON DELETE CASCADE,
    message_id INTEGER NOT NULL,
    match_id TEXT NOT NULL REFERENCES mm_match_chats(match_id) ON DELETE CASCADE,
    PRIMARY KEY (chat_id, message_id)
);

CREATE TABLE mm_telegram_ended_targets (
    chat_id INTEGER PRIMARY KEY REFERENCES mm_telegram_links(chat_id) ON DELETE CASCADE
);

CREATE TRIGGER mm_clear_ended_chat_targets AFTER UPDATE OF status ON mm_match_chats
WHEN NEW.status <> 'open' AND OLD.status <> NEW.status
BEGIN
    INSERT OR IGNORE INTO mm_telegram_ended_targets(chat_id)
        SELECT chat_id FROM mm_telegram_chat_targets WHERE match_id=NEW.match_id;
    DELETE FROM mm_telegram_chat_targets WHERE match_id=NEW.match_id;
END;
