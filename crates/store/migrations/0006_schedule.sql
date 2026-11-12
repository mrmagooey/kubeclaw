-- crates/store/migrations/0006_schedule.sql

-- Cron and one-shot only (M2a spec §6.1): "a scheduled turn that decides"
-- -- a condition-evaluation engine is a separate, unbuilt product.
-- principal/channel_instance_id/conversation_ref are pinned at creation
-- from the creating turn's already-resolved context (M2a spec §6.1's
-- security crux) -- this table has no way to represent "argument supplied
-- by the model" for any of the three, which is deliberate.
--
-- There is no separate `status` column: `failed_reason IS NULL` *is* this
-- table's only notion of "active". A schedule that has failed (M2a spec
-- §6.2's fire-time deny) is excluded from due_schedules by that same
-- condition, permanently -- there is no path back to active.
CREATE TABLE schedule (
    id                  UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    principal           UUID NOT NULL REFERENCES "user"(id) ON DELETE CASCADE,
    channel_instance_id TEXT NOT NULL REFERENCES channel_instance(id) ON DELETE CASCADE,
    conversation_ref    TEXT NOT NULL,
    payload             TEXT NOT NULL,
    trigger_kind        TEXT NOT NULL CHECK (trigger_kind IN ('cron', 'one_shot')),
    cron_expr           TEXT,
    run_at              TIMESTAMPTZ,
    next_fire_at        TIMESTAMPTZ NOT NULL,
    -- M2a spec §6.3: "at most one undelivered result per schedule" -- a
    -- firing is suppressed while a prior result is still pending delivery.
    pending_delivery    BOOLEAN NOT NULL DEFAULT false,
    failed_reason       TEXT,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK (
        (trigger_kind = 'cron' AND cron_expr IS NOT NULL AND run_at IS NULL) OR
        (trigger_kind = 'one_shot' AND run_at IS NOT NULL AND cron_expr IS NULL)
    )
);

-- Partial index matching due_schedules' own WHERE clause exactly, so the
-- scheduler's poll stays a fast index scan even with a large failed/history
-- tail.
CREATE INDEX schedule_due_idx ON schedule(next_fire_at) WHERE failed_reason IS NULL;
CREATE INDEX schedule_principal_idx ON schedule(principal);
