-- docs/specs/2026-11-30-v2-durable-turns.md T2: one row per turn, from admission to end, so a queued inbound message and a turn cut by
-- a restart are recoverable. `id` is the turn id (reused when a queued row is resumed). `owner_instance` / `lease_until` follow the
-- agent_run pattern (0076): the live process renews its unfinished rows, another process claims lapsed ones.
-- `payload` holds an inbound turn's data until the user message row exists (or the row ends); it is nulled then (T12).
CREATE TABLE turn (
    id                  UUID        PRIMARY KEY,
    kind                TEXT        NOT NULL CHECK (kind IN ('inbound', 'scheduled', 'task_result', 'task_group_result')),
    channel_instance_id TEXT        NOT NULL REFERENCES channel_instance (id) ON DELETE CASCADE,
    conversation_ref    TEXT        NOT NULL,
    principal_id        UUID        NOT NULL REFERENCES "user" (id) ON DELETE CASCADE,
    conversation_id     UUID        NULL REFERENCES conversation (id) ON DELETE CASCADE,
    source_ref          TEXT,
    payload             JSONB,
    state               TEXT        NOT NULL CHECK (state IN ('queued', 'running', 'ended')),
    end_reason          TEXT        CHECK (end_reason IN ('completed', 'failed', 'cancelled', 'interrupted', 'expired', 'released')),
    end_routed_at       TIMESTAMPTZ,
    owner_instance      UUID        NOT NULL,
    lease_until         TIMESTAMPTZ NOT NULL,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    started_at          TIMESTAMPTZ,
    ended_at            TIMESTAMPTZ,
    CONSTRAINT turn_end_reason_shape CHECK ((state = 'ended') = (end_reason IS NOT NULL))
);

-- Lease renewal and lapsed-row recovery scan only unfinished rows.
CREATE INDEX turn_unfinished_lease ON turn (lease_until) WHERE state <> 'ended';
-- The per-slot queue order of unfinished rows.
CREATE INDEX turn_unfinished_slot ON turn (channel_instance_id, conversation_ref, created_at) WHERE state <> 'ended';
-- Retention: ended rows by the time they ended.
CREATE INDEX turn_ended_retention ON turn (ended_at) WHERE state = 'ended';
-- Conversation erase and the conversation FK cascade.
CREATE INDEX turn_conversation_idx ON turn (conversation_id) WHERE conversation_id IS NOT NULL;
-- Principal FK cascade.
CREATE INDEX turn_principal_idx ON turn (principal_id);
