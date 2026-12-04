-- Partial indexes for the given-up outbox rows (docs/specs/2026-11-29-v2-runtime-visibility.md, outbox backlog gauges). The coordinator's
-- outbox sampler counts `gave_up_at IS NOT NULL` every 15 s, and delivered and given-up rows are never pruned, so without these the
-- count scans the whole table. Only given-up rows are indexed, so each index stays tiny once built. Plain CREATE INDEX, not CONCURRENTLY:
-- migrations run in a transaction. Because delivered and given-up rows are never pruned, the tables are NOT necessarily small on a
-- long-lived install: the one-time build scans the whole table under a lock that blocks writes to it. It runs at startup, before any
-- listener serves, and adds that scan time to that one startup.
CREATE INDEX IF NOT EXISTS principal_lifecycle_outbox_gave_up
    ON principal_lifecycle_outbox (gave_up_at)
    WHERE gave_up_at IS NOT NULL;
CREATE INDEX IF NOT EXISTS task_event_outbox_gave_up
    ON task_event_outbox (gave_up_at)
    WHERE gave_up_at IS NOT NULL;
