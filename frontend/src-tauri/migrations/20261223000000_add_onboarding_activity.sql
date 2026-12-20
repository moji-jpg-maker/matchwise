CREATE TABLE mm_onboarding_sessions (
    chat_id INTEGER PRIMARY KEY,
    telegram_user_id INTEGER NOT NULL,
    state TEXT NOT NULL,
    challenge TEXT NOT NULL,
    candidate_profile_ids TEXT NOT NULL DEFAULT '[]',
    attempts INTEGER NOT NULL DEFAULT 0,
    question_index INTEGER NOT NULL DEFAULT 0,
    locked_until TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE mm_telegram_identities (
    profile_id TEXT NOT NULL REFERENCES mm_profiles(id) ON DELETE CASCADE,
    telegram_user_id INTEGER NOT NULL,
    verified_at TEXT NOT NULL,
    source TEXT NOT NULL,
    PRIMARY KEY (profile_id, telegram_user_id)
);
CREATE INDEX mm_telegram_identity_by_account ON mm_telegram_identities(telegram_user_id);

INSERT INTO mm_telegram_identities
SELECT profile_id, telegram_user_id, consented_at, 'link'
FROM mm_telegram_links
WHERE consented_at IS NOT NULL;

CREATE TRIGGER mm_remember_consented_telegram_identity
AFTER UPDATE OF consented_at ON mm_telegram_links
WHEN NEW.consented_at IS NOT NULL
BEGIN
    INSERT INTO mm_telegram_identities (profile_id, telegram_user_id, verified_at, source)
    VALUES (NEW.profile_id, NEW.telegram_user_id, NEW.consented_at, 'link')
    ON CONFLICT(profile_id, telegram_user_id) DO UPDATE SET verified_at = excluded.verified_at;
END;

ALTER TABLE mm_outbox ADD COLUMN dedupe_key TEXT;
CREATE UNIQUE INDEX mm_outbox_dedupe ON mm_outbox(dedupe_key);

CREATE TABLE mm_template_applications (
    profile_id TEXT NOT NULL REFERENCES mm_profiles(id) ON DELETE CASCADE,
    template_hash TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (profile_id, template_hash)
);

CREATE TABLE mm_activity (
    id INTEGER PRIMARY KEY,
    audience TEXT NOT NULL CHECK (audience IN ('candidate', 'staff')),
    profile_id TEXT REFERENCES mm_profiles(id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    parameters TEXT NOT NULL DEFAULT '{}',
    dedupe_key TEXT NOT NULL UNIQUE,
    status TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'resolved', 'read')),
    delivery_state TEXT NOT NULL DEFAULT 'pending',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX mm_activity_inbox ON mm_activity(audience, profile_id, status);

CREATE TABLE mm_onboarding_notices (
    chat_id INTEGER PRIMARY KEY REFERENCES mm_onboarding_sessions(chat_id) ON DELETE CASCADE,
    decision TEXT NOT NULL CHECK (decision IN ('approved_new', 'code_required')),
    attempts INTEGER NOT NULL DEFAULT 0,
    next_attempt_at TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending'
);
