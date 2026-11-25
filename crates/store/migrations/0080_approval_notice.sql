-- docs/specs/2026-11-25-v2-parked-approval-notices.md A1, A4, A5: the outbox of channel notices for parked background approvals, and the
-- columns on `approval_request` that the notices and the channel decision use.
--
-- `text` of a `created` row holds the one-time code in plaintext until the row is delivered or its request resolves; only the SHA-256
-- of the code lives on the request (`channel_code_hash`). The FK cascades only when a resolved request is pruned: erasure cancels
-- requests, it never deletes them, so the erase paths delete their notices explicitly (A11). `principal` has no FK, like
-- `approval_request.principal` and `hook_notice.principal`.
CREATE TABLE approval_notice (
    id               BIGSERIAL PRIMARY KEY,
    approval_id      UUID        NOT NULL REFERENCES approval_request (id) ON DELETE CASCADE,
    kind             TEXT        NOT NULL CHECK (kind IN ('created', 'resolved')),
    principal        UUID        NOT NULL,
    channel_instance TEXT        NOT NULL,
    conversation_ref TEXT        NOT NULL,
    text             TEXT        NOT NULL,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (approval_id, kind)
);
-- The worker walks one instance's queue oldest first; erase and the prune use the other two.
CREATE INDEX approval_notice_instance_created_idx ON approval_notice (channel_instance, created_at, id);
CREATE INDEX approval_notice_conv_idx ON approval_notice (channel_instance, conversation_ref);
CREATE INDEX approval_notice_principal_idx ON approval_notice (principal);
CREATE INDEX approval_notice_resolved_created_idx ON approval_notice (created_at) WHERE kind = 'resolved';

ALTER TABLE approval_request ADD COLUMN channel_code_hash TEXT;
ALTER TABLE approval_request ADD COLUMN channel_approve BOOLEAN NOT NULL DEFAULT false;
ALTER TABLE approval_request ADD COLUMN announced_at TIMESTAMPTZ;
-- The channel decision's lookup (A5) and the park-time collision check (A12).
CREATE INDEX approval_request_channel_code_idx ON approval_request (channel_instance, conversation_ref, channel_code_hash)
    WHERE parked AND state = 'pending';
