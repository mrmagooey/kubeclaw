-- Task groups (docs/specs/2026-10-30-v2-task-join.md 4.2): `kubeclaw/join_tasks` groups 2..20 of a conversation's background tasks so
-- ONE follow-up turn delivers them all. `task_group.next_attempt_at` is the group's lease (the task table has no lease column).
-- Locking (as for 0061): `task.group_id` is metadata-only (nullable, no default); the FK adds a brief lock on `task`; the new `task`
-- index is partial and starts empty.
CREATE TABLE task_group (
    id                  UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    principal           UUID NOT NULL REFERENCES "user"(id) ON DELETE CASCADE,
    conversation_id     UUID NOT NULL REFERENCES conversation(id) ON DELETE CASCADE,
    channel_instance_id TEXT NOT NULL,     -- copy, like task.channel_instance_id (no FK; 0008 precedent)
    conversation_ref    TEXT NOT NULL,     -- copy; erased with the group
    size                SMALLINT NOT NULL CHECK (size BETWEEN 2 AND 20),   -- tasks joined; the "n" of the header
    wait_until          TIMESTAMPTZ NOT NULL,
    ready_at            TIMESTAMPTZ,
    status              TEXT NOT NULL DEFAULT 'open'
        CHECK (status IN ('open','delivered','undeliverable','refused','empty')),
    delivery_attempts   INTEGER NOT NULL DEFAULT 0,
    next_attempt_at     TIMESTAMPTZ,       -- the lease: NULL until ready, then due time / backoff / 600 s lease
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT task_group_ready_shape CHECK (status = 'open' OR ready_at IS NOT NULL),
    CONSTRAINT task_group_wait_max CHECK (wait_until <= created_at + interval '24 hours')
);
ALTER TABLE task ADD COLUMN group_id UUID REFERENCES task_group(id) ON DELETE SET NULL;
CREATE INDEX task_group_member_idx ON task (group_id) WHERE group_id IS NOT NULL;
CREATE INDEX task_group_due_idx ON task_group (next_attempt_at) WHERE status = 'open' AND ready_at IS NOT NULL;
CREATE INDEX task_group_unready_idx ON task_group (wait_until) WHERE status = 'open' AND ready_at IS NULL;
CREATE INDEX task_group_conversation_idx ON task_group (conversation_id);
CREATE INDEX task_group_principal_idx ON task_group (principal);

-- Deleting a conversation cascades its task_group rows AND runs 0029's cancel trigger. The trigger's UPDATE makes a task row version
-- inside the deleting transaction, so the later `conversation_id` SET NULL update re-checks the `group_id` FK against an already
-- deleted group (23503). The trigger therefore also clears `group_id` on the running members it cancels (otherwise 0030's definition, verbatim).
CREATE OR REPLACE FUNCTION cancel_tasks_of_conversation() RETURNS trigger AS $$
BEGIN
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
         CASE WHEN source = 'job' THEN 'tool:' ELSE 'capability:' END || capability FROM upd;
  RETURN OLD;
END $$ LANGUAGE plpgsql;
