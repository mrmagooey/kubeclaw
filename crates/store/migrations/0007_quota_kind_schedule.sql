-- crates/store/migrations/0007_quota_kind_schedule.sql

-- Widens quota_bucket.kind to cover schedule creation and schedule firing
-- (architecture spec §4.4, M2a spec §7). 0004_audit_quota.sql's inline,
-- unnamed CHECK on `kind` only allowed 'llm_turn' and 'tool_invocation';
-- Postgres auto-named it quota_bucket_kind_check, which is why this can
-- target it by name rather than needing to guess. Widening a CHECK is
-- additive: every row that satisfied the old constraint still satisfies
-- this one, so there is nothing to backfill.
ALTER TABLE quota_bucket DROP CONSTRAINT quota_bucket_kind_check;
ALTER TABLE quota_bucket ADD CONSTRAINT quota_bucket_kind_check
    CHECK (kind IN ('llm_turn', 'tool_invocation', 'schedule_create', 'schedule_fire'));
