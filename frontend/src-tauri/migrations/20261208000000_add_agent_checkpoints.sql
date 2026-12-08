-- Durable business checkpoints live beside review receipts. Existing rows are
-- reviews; checkpoints are scheduled by the introduction transaction and by
-- the schedule_checkpoint tool. subject_key makes scheduling idempotent.
ALTER TABLE mm_agent_steps ADD COLUMN kind TEXT NOT NULL DEFAULT 'review';
ALTER TABLE mm_agent_steps ADD COLUMN subject_key TEXT;
CREATE UNIQUE INDEX idx_mm_agent_steps_subject
    ON mm_agent_steps(subject_key)
    WHERE subject_key IS NOT NULL;
CREATE INDEX idx_mm_agent_steps_kind_due
    ON mm_agent_steps(kind, status, due_at, id);

-- Outbound admission receipts are idempotent per UTC day and message kind.
-- Legacy rows keep an empty kind sentinel and stay outside the unique index.
ALTER TABLE mm_agent_messages ADD COLUMN day TEXT NOT NULL DEFAULT '';
ALTER TABLE mm_agent_messages ADD COLUMN kind TEXT NOT NULL DEFAULT '';
UPDATE mm_agent_messages SET day = date(reserved_at, 'unixepoch');
CREATE UNIQUE INDEX idx_mm_agent_messages_day
    ON mm_agent_messages(profile_id, match_id, kind, day)
    WHERE match_id IS NOT NULL AND kind <> '';
