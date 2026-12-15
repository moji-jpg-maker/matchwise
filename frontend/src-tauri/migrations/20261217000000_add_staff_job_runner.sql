-- Durable staff jobs. The table existed but was unused; these columns turn it into a real work queue with
-- stages, retries, cancellation and deadlines. Everything is additive so an existing database upgrades in place.
ALTER TABLE mm_staff_jobs ADD COLUMN payload TEXT;
ALTER TABLE mm_staff_jobs ADD COLUMN stage TEXT;
ALTER TABLE mm_staff_jobs ADD COLUMN step_index INTEGER;
ALTER TABLE mm_staff_jobs ADD COLUMN step_total INTEGER;
ALTER TABLE mm_staff_jobs ADD COLUMN done_count INTEGER;
ALTER TABLE mm_staff_jobs ADD COLUMN total_count INTEGER;
ALTER TABLE mm_staff_jobs ADD COLUMN error_category TEXT;
ALTER TABLE mm_staff_jobs ADD COLUMN error_detail TEXT;
ALTER TABLE mm_staff_jobs ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0;
ALTER TABLE mm_staff_jobs ADD COLUMN cancel_requested INTEGER NOT NULL DEFAULT 0;
ALTER TABLE mm_staff_jobs ADD COLUMN dedupe_key TEXT;
ALTER TABLE mm_staff_jobs ADD COLUMN started_at TEXT;
ALTER TABLE mm_staff_jobs ADD COLUMN deadline_at TEXT;
ALTER TABLE mm_staff_jobs ADD COLUMN finished_at TEXT;

CREATE INDEX IF NOT EXISTS idx_mm_staff_jobs_status ON mm_staff_jobs (status);
CREATE INDEX IF NOT EXISTS idx_mm_staff_jobs_dedupe ON mm_staff_jobs (dedupe_key, status);
