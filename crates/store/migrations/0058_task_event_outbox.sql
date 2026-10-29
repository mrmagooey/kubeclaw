-- crates/store/migrations/0058_task_event_outbox.sql
-- docs/specs/2026-10-28-v2-task-complete-hook.md section 3: the durable outbox of `kubeclaw.on_task_complete` events. One row per
-- (event, declaring capability), written in the SAME transaction/statement as the terminal transition of a task
-- (`complete_task` x2, the sweeper's `timeout_overdue`). `status` is AUDIT ONLY: the payload status is read from the live task row.
-- `result_text` is a bounded (16,000 characters) snapshot taken only for a capability with hook_config include_result = true; it is
-- NULLed when the row is delivered or given up. No ordering guard (unlike principal_lifecycle_outbox): task events are independent facts.
-- `principal` is denormalised so the principal erase can delete without a join; tasks are scrubbed in place on erase, never deleted,
-- so no cascade would fire. There is deliberately no foreign key to capability_manifest or channel_instance: the worker gives such rows up.
CREATE TABLE task_event_outbox (
    id               BIGSERIAL   PRIMARY KEY,
    event_id         UUID        NOT NULL,
    task_id          UUID        NOT NULL REFERENCES task(id) ON DELETE CASCADE,
    principal        UUID        NOT NULL,
    capability       TEXT        NOT NULL,
    status           TEXT        NOT NULL CHECK (status IN ('completed','failed','timed_out')),
    occurred_at      TIMESTAMPTZ NOT NULL,
    result_text      TEXT        NULL,
    result_truncated BOOLEAN     NULL,
    attempts         INTEGER     NOT NULL DEFAULT 0,
    next_attempt_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    leased_until     TIMESTAMPTZ NULL,
    delivered_at     TIMESTAMPTZ NULL,
    gave_up_at       TIMESTAMPTZ NULL,
    last_error       TEXT        NULL,
    UNIQUE (event_id, capability)
);
CREATE INDEX task_event_outbox_pending ON task_event_outbox (next_attempt_at)
    WHERE delivered_at IS NULL AND gave_up_at IS NULL;
CREATE INDEX task_event_outbox_principal ON task_event_outbox (principal)
    WHERE delivered_at IS NULL AND gave_up_at IS NULL;
-- ON DELETE CASCADE from task would otherwise sequentially scan this table for every task delete.
CREATE INDEX task_event_outbox_task ON task_event_outbox (task_id);
