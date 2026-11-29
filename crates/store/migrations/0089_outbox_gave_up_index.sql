-- Partial indexes for the given-up outbox rows (docs/specs/2026-11-29-v2-runtime-visibility.md, outbox backlog gauges). The coordinator's
-- outbox sampler counts `gave_up_at IS NOT NULL` every 15 s, and delivered and given-up rows are never pruned, so without these the
-- count scans the whole table. Only given-up rows are indexed, so each index stays tiny. Plain CREATE INDEX, not CONCURRENTLY: migrations
-- run in a transaction, and both tables are small outbox tables.
CREATE INDEX IF NOT EXISTS principal_lifecycle_outbox_gave_up
    ON principal_lifecycle_outbox (gave_up_at)
    WHERE gave_up_at IS NOT NULL;
CREATE INDEX IF NOT EXISTS task_event_outbox_gave_up
    ON task_event_outbox (gave_up_at)
    WHERE gave_up_at IS NOT NULL;
