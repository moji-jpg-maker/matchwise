-- Matchwise M14 phase 2: the one acknowledgment message the candidate bot sends for a photo or album.
--
-- The bot replies "Photo received — saving it now" before the bytes are downloaded. This column lets the downloader
-- edit that same message to "saved" or "please resend" once the outcome is known. It is nullable: a photo added from
-- the matchmaker's side, or one that arrived during registration, has no acknowledgment to edit.
ALTER TABLE mm_profile_photos ADD COLUMN ack_message_id INTEGER;
