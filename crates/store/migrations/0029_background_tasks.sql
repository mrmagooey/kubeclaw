-- crates/store/migrations/0029_background_tasks.sql
--
-- G5b background tasks (docs/specs/2026-10-06-v2-background-tasks.md §4). One row per task a
-- capability reports from `tools/call`. Rows are never deleted by the application (a terminal
-- (capability, external_id) pair must stay unique forever); `result_content` is nulled after delivery.
-- Locking: the DROP/ADD CONSTRAINT pair at the end takes a brief ACCESS EXCLUSIVE lock on
-- quota_bucket (a small table) and re-validates every row; quota admission waits for it.

CREATE TABLE task (
    id                  UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    -- 'capability' (G5b) | 'job' (G5c: a background registry tool Job). `capability` holds the
    -- capability manifest name (G5c: the tool name).
    source              TEXT NOT NULL CHECK (source IN ('capability', 'job')),
    capability          TEXT NOT NULL,
    external_id         TEXT NOT NULL
        CHECK (external_id ~ '^[A-Za-z0-9][A-Za-z0-9._:-]{0,127}$'),
    -- external_id ASCII-lowercased BY THE APPLICATION (R3); the unique key. Never SQL lower().
    external_key        TEXT NOT NULL
        CHECK (external_key ~ '^[a-z0-9][a-z0-9._:-]{0,127}$'),
    principal           UUID NOT NULL REFERENCES "user"(id) ON DELETE CASCADE,
    -- NO foreign key to channel_instance (0008 precedent: an orphaned row is a deliberate,
    -- visible state); deletion is handled by the conversation trigger below.
    channel_instance_id TEXT NOT NULL,
    conversation_ref    TEXT NOT NULL,
    conversation_id     UUID REFERENCES conversation(id) ON DELETE SET NULL,
    origin_turn_id      TEXT NOT NULL,
    description         TEXT NOT NULL
        -- The ONE description rule (Rust: `task::valid_description`): no Unicode Cc control character (U+0001-U+001F,
        -- U+007F-U+009F; NUL cannot be stored) and no line/paragraph separator (U+2028/U+2029). Explicit ranges, NOT
        -- `[[:cntrl:]]`, whose set depends on the database locale.
        CHECK (char_length(description) BETWEEN 1 AND 200
               AND description !~ '[\x01-\x1f\x7f-\x9f\u2028\u2029]'),
    status              TEXT NOT NULL DEFAULT 'running'
        CHECK (status IN ('running', 'completed', 'failed', 'cancelled', 'timed_out')),
    delivery_status     TEXT NOT NULL DEFAULT 'none'
        CHECK (delivery_status IN ('none', 'pending', 'delivered', 'undeliverable', 'refused')),
    delivery_attempts   INTEGER NOT NULL DEFAULT 0,
    delivery_reason     TEXT,          -- why a delivery ended undeliverable / refused
    next_attempt_at     TIMESTAMPTZ,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    deadline_at         TIMESTAMPTZ NOT NULL,
    ended_at            TIMESTAMPTZ,
    delivered_at        TIMESTAMPTZ,
    cancelled_by        TEXT,          -- 'tool:<uuid>' | 'admin:<uuid>' | 'system:<reason>'
    cancel_reason       TEXT,
    result_is_error     BOOLEAN,
    result_preview      TEXT,
    result_content      JSONB,
    nested_calls        INTEGER NOT NULL DEFAULT 0,
    cap_notified_at     TIMESTAMPTZ,
    cap_notify_attempts INTEGER NOT NULL DEFAULT 0,
    notice_sent_at      TIMESTAMPTZ,
    CONSTRAINT task_ended_shape CHECK ((status = 'running') = (ended_at IS NULL)),
    CONSTRAINT task_cancel_shape CHECK ((status = 'cancelled') = (cancelled_by IS NOT NULL)),
    CONSTRAINT task_result_shape CHECK (
        (status IN ('completed', 'failed')) = (result_preview IS NOT NULL)
        AND (status IN ('completed', 'failed')) = (result_is_error IS NOT NULL)
        AND (result_content IS NULL OR status IN ('completed', 'failed'))),
    CONSTRAINT task_delivery_shape CHECK (
        (status IN ('running', 'cancelled')) = (delivery_status = 'none')),
    CONSTRAINT task_deadline_max CHECK (deadline_at <= created_at + interval '7 days')
);

-- Permanent, case-insensitive uniqueness per capability (R3). Never deleted from, so an id is never reused.
CREATE UNIQUE INDEX task_capability_external_id_idx ON task (capability, external_key);
CREATE INDEX task_conversation_idx
    ON task (principal, channel_instance_id, conversation_ref, created_at DESC);
CREATE INDEX task_running_deadline_idx ON task (deadline_at) WHERE status = 'running';
CREATE INDEX task_principal_running_idx ON task (principal) WHERE status = 'running';
-- Non-partial on purpose: the ON DELETE SET NULL action's `UPDATE task ... WHERE conversation_id = $1` has no
-- status predicate, so a partial index could not serve it (it would seq-scan a table that never shrinks).
CREATE INDEX task_conversation_running_idx ON task (conversation_id);
CREATE INDEX task_pending_delivery_idx ON task (next_attempt_at) WHERE delivery_status = 'pending';
-- `cap_notify_attempts < 3` = MAX_CAP_NOTIFY_ATTEMPTS: a row whose attempts are spent never notifies again, so it
-- must not stay in the index for `pending_capability_notices` to re-scan every tick.
CREATE INDEX task_cap_notify_idx ON task (ended_at)
    WHERE source = 'capability' AND status IN ('cancelled', 'timed_out')
      AND cap_notified_at IS NULL AND cap_notify_attempts < 3;

-- R6: deleting a conversation (directly, or by channel-instance cascade) cancels its running tasks.
-- R9: each system cancellation is audited in the same statement (principal NULL = the coordinator).
CREATE FUNCTION cancel_tasks_of_conversation() RETURNS trigger AS $$
BEGIN
  WITH upd AS (
    UPDATE task SET status = 'cancelled', ended_at = now(),
                    cancelled_by = 'system:conversation_deleted',
                    cancel_reason = 'conversation_deleted'
     WHERE conversation_id = OLD.id AND status = 'running'
     RETURNING id, capability)
  INSERT INTO authz_audit (principal, verb, resource, verdict, reason, via)
  SELECT NULL::uuid, 'invoke', 'task:' || id::text, 'allow',
         'task cancelled by system: conversation_deleted', 'capability:' || capability FROM upd;
  RETURN OLD;
END $$ LANGUAGE plpgsql;
CREATE TRIGGER conversation_cancels_tasks BEFORE DELETE ON conversation
  FOR EACH ROW EXECUTE FUNCTION cancel_tasks_of_conversation();

-- The task_create quota kind (widened exactly as 0007, 0025 and 0028 widened it). No bucket is
-- seeded: a named principal without a bucket is unrestricted, the anonymous principal fails closed.
ALTER TABLE quota_bucket DROP CONSTRAINT quota_bucket_kind_check;
ALTER TABLE quota_bucket ADD CONSTRAINT quota_bucket_kind_check CHECK (kind IN
  ('llm_turn','tool_invocation','schedule_create','schedule_fire','llm_call','embedding_call',
   'task_create'));
