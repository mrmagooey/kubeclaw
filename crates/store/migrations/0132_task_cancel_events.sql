-- docs/specs/2026-12-29-v2-task-cancel-events.md 4.4: a cancelled task is told to every capability that declares the
-- `on_task_complete` hook, so the outbox status CHECK accepts `cancelled`. No row is rewritten.
ALTER TABLE task_event_outbox DROP CONSTRAINT task_event_outbox_status_check;
ALTER TABLE task_event_outbox ADD CONSTRAINT task_event_outbox_status_check
    CHECK (status IN ('completed', 'failed', 'timed_out', 'cancelled'));

-- A deleted conversation cancels its running tasks (the 0127 body: the same lock order, the Jobs' registry rows ended and the
-- audit rows in the same statement) and writes the event rows of the top-level tasks it cancelled, as `enqueue_in_tx` does: one
-- row per capability declaring either hook spelling (`upstream IS NULL`), one `event_id` per task, `occurred_at = ended_at`.
CREATE OR REPLACE FUNCTION cancel_tasks_of_conversation() RETURNS trigger AS $$
BEGIN
  PERFORM id FROM task
   WHERE conversation_id = OLD.id AND status = 'running'
   ORDER BY (parent_task_id IS NOT NULL), id
   FOR NO KEY UPDATE;
  WITH upd AS (
    UPDATE task SET status = 'cancelled', ended_at = now(),
                    cancelled_by = 'system:conversation_deleted',
                    cancel_reason = 'conversation_deleted',
                    group_id = NULL
     WHERE conversation_id = OLD.id AND status = 'running'
     RETURNING id, capability, source, principal, ended_at, parent_task_id),
  ended AS (
    UPDATE egress_workload w SET ended_at = now() FROM upd
     WHERE upd.source = 'job' AND w.job_id = upd.id AND w.ended_at IS NULL),
  ev AS (SELECT id, gen_random_uuid() AS event_id FROM upd),
  ins AS (
    INSERT INTO task_event_outbox (event_id, task_id, principal, capability, status, occurred_at)
    SELECT ev.event_id, upd.id, upd.principal, m.name, 'cancelled', upd.ended_at
      FROM upd JOIN ev ON ev.id = upd.id
      JOIN capability_manifest m ON m.upstream IS NULL
       AND m.hooks && ARRAY['kubeclaw.on_task_complete', 'kubeclaw/on_task_complete']::text[]
     WHERE upd.parent_task_id IS NULL)
  INSERT INTO authz_audit (principal, verb, resource, verdict, reason, via)
  SELECT NULL::uuid, 'invoke', 'task:' || id::text, 'allow',
         'task cancelled by system: conversation_deleted',
         CASE WHEN source = 'job' THEN 'tool:' WHEN source = 'agent' THEN 'agent:' ELSE 'capability:' END || capability FROM upd;
  RETURN OLD;
END $$ LANGUAGE plpgsql;
