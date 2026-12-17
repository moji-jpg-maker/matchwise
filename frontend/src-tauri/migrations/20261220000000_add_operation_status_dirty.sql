ALTER TABLE mm_intake_queue ADD COLUMN receipt_dirty INTEGER NOT NULL DEFAULT 0;
ALTER TABLE mm_staff_jobs ADD COLUMN message_dirty INTEGER NOT NULL DEFAULT 0;

ALTER TABLE mm_intake_queue ADD COLUMN receipt_revision INTEGER NOT NULL DEFAULT 0;
ALTER TABLE mm_intake_queue ADD COLUMN source_message_id INTEGER;
ALTER TABLE mm_staff_jobs ADD COLUMN message_revision INTEGER NOT NULL DEFAULT 0;
ALTER TABLE mm_staff_jobs ADD COLUMN message_keyboard TEXT;

CREATE TRIGGER mm_intake_receipt_dirty AFTER UPDATE OF status, text, photos ON mm_intake_queue
BEGIN
    UPDATE mm_intake_queue SET receipt_dirty = 1, receipt_revision = receipt_revision + 1 WHERE id = NEW.id;
    UPDATE mm_intake_queue SET receipt_dirty = 1, receipt_revision = receipt_revision + 1
        WHERE NEW.status = 'done' AND status = 'duplicate' AND org_id = NEW.org_id AND text_hash = NEW.text_hash;
END;

CREATE TRIGGER mm_staff_message_dirty AFTER UPDATE OF status, stage ON mm_staff_jobs
BEGIN
    UPDATE mm_staff_jobs SET message_dirty = 1, message_revision = message_revision + 1 WHERE id = NEW.id;
END;

CREATE TRIGGER mm_intake_receipt_created AFTER INSERT ON mm_intake_queue WHEN NEW.chat_id IS NOT NULL
BEGIN
    UPDATE mm_intake_queue SET receipt_dirty = 1 WHERE id = NEW.id;
END;

CREATE TRIGGER mm_staff_message_created AFTER INSERT ON mm_staff_jobs
BEGIN
    UPDATE mm_staff_jobs SET message_dirty = 1 WHERE id = NEW.id;
END;
ALTER TABLE mm_staff_jobs ADD COLUMN batch_prefix TEXT;
