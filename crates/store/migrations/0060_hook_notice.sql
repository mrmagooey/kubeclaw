-- Hook notices (docs/specs/2026-10-30-v2-hook-notices.md 4.4): capability-authored text queued for the conversation a hook ran for.
-- No foreign keys: the table is pruned (24 h) and erased explicitly, a row the rate limit counts must not vanish through a cascade,
-- and channel/principal state is re-checked at send time.
CREATE TABLE hook_notice (
    id               UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    principal        UUID        NOT NULL,
    capability       TEXT        NOT NULL,
    hook             TEXT        NOT NULL,
    channel_instance TEXT        NOT NULL,
    conversation_ref TEXT        NOT NULL,
    turn_id          UUID        NULL,
    text             TEXT        NOT NULL,
    dedupe_key       TEXT        NOT NULL UNIQUE,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    sent_at          TIMESTAMPTZ NULL
);
CREATE INDEX hook_notice_due_idx   ON hook_notice (created_at) WHERE sent_at IS NULL;
CREATE INDEX hook_notice_rate_idx  ON hook_notice (principal, capability, created_at);
CREATE INDEX hook_notice_conv_idx  ON hook_notice (channel_instance, conversation_ref);
