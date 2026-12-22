-- Capability-started background runs (docs/specs/2026-12-22-v2-capability-background-runs.md B3, B7).
ALTER TABLE task ADD COLUMN parent_task_id UUID NULL REFERENCES task(id) ON DELETE CASCADE;
ALTER TABLE task ADD CONSTRAINT task_parent_shape CHECK (parent_task_id IS NULL OR source = 'agent');
CREATE INDEX task_parent_idx ON task (parent_task_id) WHERE parent_task_id IS NOT NULL;

CREATE OR REPLACE FUNCTION task_cancel_children() RETURNS trigger AS $$
BEGIN
  WITH upd AS (
    UPDATE task SET status = 'cancelled', ended_at = now(),
                    cancelled_by = 'task:' || NEW.id::text,
                    cancel_reason = 'parent_ended',
                    group_id = NULL
     WHERE parent_task_id = NEW.id AND status = 'running'
     RETURNING id, capability)
  INSERT INTO authz_audit (principal, verb, resource, verdict, reason, via)
  SELECT NULL::uuid, 'invoke', 'task:' || id::text, 'allow',
         'task cancelled: parent task ended',
         'agent:' || capability FROM upd;
  RETURN NEW;
END $$ LANGUAGE plpgsql;

CREATE TRIGGER task_parent_ended AFTER UPDATE OF status ON task
  FOR EACH ROW
  WHEN (OLD.status = 'running' AND NEW.status <> 'running' AND NEW.source = 'capability')
  EXECUTE FUNCTION task_cancel_children();
