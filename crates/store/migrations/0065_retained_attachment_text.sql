-- docs/specs/2026-11-08-v2-retained-attachment-text.md section 5: text an on_attachment hook derived, kept with the binding.
-- Metadata-only: one nullable column, no default, no backfill, no index (reads go through the existing (instance, sha256) index
-- and the message join).
ALTER TABLE message_attachment ADD COLUMN retained JSONB NULL;
COMMENT ON COLUMN message_attachment.retained IS 'array of {by, text}, in capability-name order; NULL when nothing was retained; removed with the binding row';
