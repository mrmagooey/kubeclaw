-- Live-Job registry: `egress_workload` also records when a Job ended and the address and uid of its pod, so a broker token held by a Job
-- can be checked against the Job being alive. Additive and nullable; no row is rewritten. A row is live while `ended_at` is NULL.
ALTER TABLE egress_workload
    ADD COLUMN ended_at timestamptz NULL,
    ADD COLUMN pod_ip   inet        NULL,
    ADD COLUMN pod_uid  text        NULL;
CREATE INDEX egress_workload_live_idx ON egress_workload (created_at) WHERE ended_at IS NULL;

-- A deleted conversation cancels its running tasks (the 0122 body); the Jobs among them also end their registry rows in the same statement,
-- task rows first, so the lock order is unchanged.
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
     RETURNING id, capability, source),
  ended AS (
    UPDATE egress_workload w SET ended_at = now() FROM upd
     WHERE upd.source = 'job' AND w.job_id = upd.id AND w.ended_at IS NULL)
  INSERT INTO authz_audit (principal, verb, resource, verdict, reason, via)
  SELECT NULL::uuid, 'invoke', 'task:' || id::text, 'allow',
         'task cancelled by system: conversation_deleted',
         CASE WHEN source = 'job' THEN 'tool:' WHEN source = 'agent' THEN 'agent:' ELSE 'capability:' END || capability FROM upd;
  RETURN OLD;
END $$ LANGUAGE plpgsql;
