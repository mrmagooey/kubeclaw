-- crates/store/migrations/0129_cap_notify_next_at.sql
--
-- docs/specs/2026-12-26-v2-guard-coverage.md GC10: the time of the next notification attempt for a capability task
-- that ended cancelled or timed out. NULL means "due now". The old partial index stopped at three attempts
-- (`cap_notify_attempts < 3`, the old attempts limit written as a literal); retries are now bounded by a 24 hour
-- window instead, so the attempts predicate goes and the index holds every undelivered ended capability task.
-- No row is rewritten.

ALTER TABLE task ADD COLUMN cap_notify_next_at TIMESTAMPTZ NULL;

DROP INDEX task_cap_notify_idx;
CREATE INDEX task_cap_notify_idx ON task (ended_at)
    WHERE source = 'capability' AND status IN ('cancelled', 'timed_out') AND cap_notified_at IS NULL;
