-- crates/store/migrations/0032_capability_health.sql
-- G6c capability health (docs/specs/2026-10-08-v2-capability-health.md section 4). One small table, one row per
-- capability at most; a missing row means `unknown`. Locking: CREATE TABLE only, no change to existing tables.
CREATE TABLE capability_health (
  name                 TEXT PRIMARY KEY REFERENCES capability_manifest (name) ON DELETE CASCADE,
  status               TEXT NOT NULL CHECK (status IN ('unknown', 'healthy', 'degraded', 'unreachable')),
  consecutive_failures INTEGER NOT NULL DEFAULT 0 CHECK (consecutive_failures >= 0),
  last_ok_at           TIMESTAMPTZ,
  last_checked_at      TIMESTAMPTZ,
  last_error           TEXT CHECK (last_error IS NULL OR (char_length(last_error) <= 256 AND last_error ~ '^[a-z0-9_]+$')),
  -- Write ordering (spec Correction C2): a strictly increasing per-process counter; a write with a LOWER seq never lands.
  seq                  BIGINT NOT NULL DEFAULT 0,
  updated_at           TIMESTAMPTZ NOT NULL DEFAULT now()
);
