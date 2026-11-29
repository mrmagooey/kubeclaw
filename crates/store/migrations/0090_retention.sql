-- Retention (docs/specs/2026-11-29-v2-retention.md T4, T8). `result_pruned_at` is set only by the retention pass when it clears
-- `result_content` of an undeliverable / refused task; the erase paths null the result without setting it.
ALTER TABLE task ADD COLUMN result_pruned_at TIMESTAMPTZ NULL;

-- Partial indexes that serve the retention batches. Plain CREATE INDEX, not CONCURRENTLY: migrations run in a transaction. Each
-- one-time build scans its whole table under a lock that blocks writes to it. It runs at startup, before any listener serves,
-- and adds that scan time to that one startup.

-- Task results still held after the delivery ended undeliverable or refused, oldest `ended_at` first.
CREATE INDEX IF NOT EXISTS task_result_retention_idx
    ON task (ended_at)
    WHERE result_content IS NOT NULL AND delivery_status IN ('undeliverable', 'refused');

-- Finished (delivered or given-up) outbox rows by the time they finished; pending rows are never in these indexes.
CREATE INDEX IF NOT EXISTS principal_lifecycle_outbox_finished
    ON principal_lifecycle_outbox ((COALESCE(delivered_at, gave_up_at)))
    WHERE delivered_at IS NOT NULL OR gave_up_at IS NOT NULL;
CREATE INDEX IF NOT EXISTS task_event_outbox_finished
    ON task_event_outbox ((COALESCE(delivered_at, gave_up_at)))
    WHERE delivered_at IS NOT NULL OR gave_up_at IS NOT NULL;
