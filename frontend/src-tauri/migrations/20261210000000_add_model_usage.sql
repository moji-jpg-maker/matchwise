-- M13 phase 6: per-call model usage for spend estimates, the circuit breaker and the anomaly monitor.
-- Deliberately carries no profile ids and no text: only the org, the time, the task kind, the outcome and the
-- character counts. The monitor deletes rows older than eight days.
CREATE TABLE IF NOT EXISTS mm_model_usage (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    org_id       TEXT NOT NULL,
    at           INTEGER NOT NULL,            -- unix seconds
    kind         TEXT NOT NULL,               -- agent | extract | pair | ...
    outcome      TEXT NOT NULL,               -- ok | rate_limited | unauthorized | unreachable | server | bad_response | invalid_action
    input_chars  INTEGER NOT NULL DEFAULT 0,
    output_chars INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_mm_model_usage_org_at ON mm_model_usage (org_id, at);
