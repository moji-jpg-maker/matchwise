ALTER TABLE mm_onboarding_sessions ADD COLUMN keyboard_cleared INTEGER NOT NULL DEFAULT 0;
ALTER TABLE mm_onboarding_sessions ADD COLUMN review_reason TEXT NOT NULL DEFAULT 'Legacy review';
ALTER TABLE mm_onboarding_sessions ADD COLUMN match_type TEXT NOT NULL DEFAULT 'Unknown';
