ALTER TABLE mm_candidate_jobs ADD COLUMN outcome TEXT
    CHECK (outcome IN ('ok', 'failed', 'timeout', 'exhausted', 'stale', 'cancelled'));
ALTER TABLE mm_candidate_jobs ADD COLUMN read_count INTEGER NOT NULL DEFAULT 0;
