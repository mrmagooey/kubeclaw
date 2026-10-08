-- crates/store/migrations/0030_background_jobs.sql
--
-- G5c background registry tool Jobs (docs/specs/2026-10-07-v2-background-tool-jobs.md §6). A tool Job is a `task`
-- row with source = 'job'; this migration qualifies the key space by source, adds the reaper bookkeeping column,
-- the partial indexes that keep the reaper and the global-cap count off a seq scan, and the tool manifest's
-- background declaration.
-- Locking: DROP INDEX / CREATE UNIQUE INDEX take an ACCESS EXCLUSIVE lock on `task` for the duration of the build,
-- and ADD CONSTRAINT task_job_key_shape scans the table once under a brief lock; task creation waits for it.
-- The `task` table is small at upgrade time (G5b has only just shipped); the second key CHECK is NOT VALID so an
-- upgrade can never fail on a legacy row.

-- 1. Key space (D4): the unique key gains `source`.
DROP INDEX task_capability_external_id_idx;
CREATE UNIQUE INDEX task_source_capability_external_id_idx
    ON task (source, capability, external_key);

-- A job row's key is always job:<uuid>; a capability row never uses the reserved prefix.
-- NOT VALID on the second: an upgrade must not fail on a legacy row (SD12); new rows are checked.
ALTER TABLE task ADD CONSTRAINT task_job_key_shape CHECK (
    source <> 'job'
    OR (external_id = 'job:' || id::text AND external_key = 'job:' || id::text));
ALTER TABLE task ADD CONSTRAINT task_capability_key_not_reserved CHECK (
    source <> 'capability' OR external_key !~ '^job:') NOT VALID;

-- 2. Reaper bookkeeping (D7). NULL = the Kubernetes objects may still exist.
ALTER TABLE task ADD COLUMN job_reaped_at TIMESTAMPTZ;
ALTER TABLE task ADD CONSTRAINT task_reaped_shape CHECK (
    job_reaped_at IS NULL OR (source = 'job' AND status <> 'running'));

-- 3. Partial indexes (round-3 (b)); the table never shrinks, so neither scan may be a seq scan.
CREATE INDEX task_job_reap_idx ON task (ended_at)
    WHERE source = 'job' AND job_reaped_at IS NULL AND status <> 'running';
CREATE INDEX task_job_running_idx ON task (created_at)
    WHERE source = 'job' AND status = 'running';

-- 4. The tool manifest's background declaration (D1, D16).
ALTER TABLE tool_manifest ADD COLUMN background_deadline_seconds INTEGER
    CHECK (background_deadline_seconds BETWEEN 1 AND 604800);

-- 5. The 0029 trigger, replaced: the audit `via` is computed from the row's source.
CREATE OR REPLACE FUNCTION cancel_tasks_of_conversation() RETURNS trigger AS $$
BEGIN
  WITH upd AS (
    UPDATE task SET status = 'cancelled', ended_at = now(),
                    cancelled_by = 'system:conversation_deleted',
                    cancel_reason = 'conversation_deleted'
     WHERE conversation_id = OLD.id AND status = 'running'
     RETURNING id, capability, source)
  INSERT INTO authz_audit (principal, verb, resource, verdict, reason, via)
  SELECT NULL::uuid, 'invoke', 'task:' || id::text, 'allow',
         'task cancelled by system: conversation_deleted',
         CASE WHEN source = 'job' THEN 'tool:' ELSE 'capability:' END || capability FROM upd;
  RETURN OLD;
END $$ LANGUAGE plpgsql;
