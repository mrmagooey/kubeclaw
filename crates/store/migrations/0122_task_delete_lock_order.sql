-- Lock order for the conversation-delete cancel trigger: parents before children.
--
-- The parent-ended trigger (0120) holds a capability parent and then updates its running children. The 0072 conversation trigger ended
-- every running task of the conversation in one UPDATE, in scan order, so it could hold a child while it waited for the parent that a
-- concurrent complete/cancel/timeout was ending: a lock cycle (40P01). Lock the conversation's running tasks first, parents (rows with no
-- parent_task_id) before children, then run the same UPDATE. Body otherwise identical to 0072.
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
     RETURNING id, capability, source)
  INSERT INTO authz_audit (principal, verb, resource, verdict, reason, via)
  SELECT NULL::uuid, 'invoke', 'task:' || id::text, 'allow',
         'task cancelled by system: conversation_deleted',
         CASE WHEN source = 'job' THEN 'tool:' WHEN source = 'agent' THEN 'agent:' ELSE 'capability:' END || capability FROM upd;
  RETURN OLD;
END $$ LANGUAGE plpgsql;
