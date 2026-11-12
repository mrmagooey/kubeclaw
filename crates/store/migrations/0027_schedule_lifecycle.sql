-- crates/store/migrations/0027_schedule_lifecycle.sql
--
-- G2 schedule lifecycle (docs/specs/2026-10-05-v2-schedule-lifecycle.md).
-- A cancelled schedule is a SOFT delete: the row is kept (audit, status
-- display, channel-deletion orphan safety) and every reader that decides
-- "may this fire / is it live" filters on cancelled_at IS NULL.
-- `cancelled_by` records who cancelled: 'tool:<principal-uuid>' (the model
-- tool, running as that principal) or 'admin:<principal-uuid>' (the admin
-- route). Both columns are set together or not at all.
ALTER TABLE schedule
    ADD COLUMN cancelled_at TIMESTAMPTZ,
    ADD COLUMN cancelled_by TEXT,
    ADD CONSTRAINT schedule_cancel_pair
        CHECK ((cancelled_at IS NULL) = (cancelled_by IS NULL));

-- due_schedules' WHERE clause gains `cancelled_at IS NULL`; keep the partial
-- index matching it exactly (0006's comment).
DROP INDEX schedule_due_idx;
CREATE INDEX schedule_due_idx ON schedule(next_fire_at)
    WHERE failed_reason IS NULL AND cancelled_at IS NULL;

-- The model list and the cancel ownership predicate both filter on the full
-- (principal, channel_instance_id, conversation_ref) tuple and order by
-- creation time.
CREATE INDEX schedule_conversation_idx
    ON schedule(principal, channel_instance_id, conversation_ref, created_at DESC);
