-- Why a profile is queued, and how the run that consumed it ended. The reason survives coalescing so the
-- scheduler can tell an event (which bypasses cooldown) from its own scan or retry.
ALTER TABLE mm_agent_work ADD COLUMN reason TEXT;
ALTER TABLE mm_agent_runs ADD COLUMN trigger TEXT;
ALTER TABLE mm_agent_runs ADD COLUMN stop_reason TEXT;

CREATE INDEX IF NOT EXISTS idx_mm_agent_runs_profile_created
    ON mm_agent_runs(org_id, profile_id, created_at);

-- Historical runs keep an honest stop reason; their trigger is unknown.
UPDATE mm_agent_runs
SET stop_reason = CASE WHEN status = 'finished' THEN 'idle' ELSE status END
WHERE status <> 'running';

DROP TRIGGER IF EXISTS mm_agent_match_status_work;
CREATE TRIGGER mm_agent_match_status_work
AFTER UPDATE OF status ON mm_matches
WHEN OLD.status <> NEW.status
BEGIN
    INSERT INTO mm_agent_work(org_id, profile_id, reason)
    VALUES (NEW.org_id, NEW.profile_a, 'match_status')
    ON CONFLICT(org_id, profile_id) DO UPDATE
    SET generation = generation + 1, reason = 'match_status';
    INSERT INTO mm_agent_work(org_id, profile_id, reason)
    VALUES (NEW.org_id, NEW.profile_b, 'match_status')
    ON CONFLICT(org_id, profile_id) DO UPDATE
    SET generation = generation + 1, reason = 'match_status';
END;
