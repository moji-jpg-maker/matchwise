CREATE TABLE mm_candidate_jobs (
    id INTEGER PRIMARY KEY,
    chat_id INTEGER NOT NULL,
    profile_id TEXT NOT NULL REFERENCES mm_profiles(id) ON DELETE CASCADE,
    kind TEXT NOT NULL DEFAULT 'template_extract' CHECK (kind = 'template_extract'),
    status TEXT NOT NULL CHECK (status IN ('starting', 'queued', 'running', 'done')),
    attempts INTEGER NOT NULL DEFAULT 0,
    message_id INTEGER,
    progress INTEGER NOT NULL DEFAULT 15,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX idx_mm_candidate_jobs_queue ON mm_candidate_jobs(status, id);
