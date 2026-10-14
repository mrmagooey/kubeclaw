-- The sender's `Inbound.native_identity` as the adapter supplied it, stored on the user message row so the `History` rpc
-- can return it. NULL for assistant/tool rows, for turns not started by an Inbound (schedules, task follow-ups) and for rows
-- written before this migration.
ALTER TABLE message ADD COLUMN native_identity TEXT;
