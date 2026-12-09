-- M13: introduction cards carry the candidate's photos. The outbox records the photo ids to send before the card
-- text, and when those photos were delivered so a retry never sends them twice.
ALTER TABLE mm_outbox ADD COLUMN media TEXT;          -- JSON array of mm_profile_photos.id, NULL when none
ALTER TABLE mm_outbox ADD COLUMN media_sent_at TEXT;  -- set once the photos have gone out
