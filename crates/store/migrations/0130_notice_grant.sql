-- crates/store/migrations/0130_notice_grant.sql
--
-- docs/specs/2026-12-27-v2-capability-notices.md: a user's consent to receive short notices from one capability, in one
-- conversation, until `expires_at`. At most one row per (principal, capability): a re-grant replaces it. No foreign keys,
-- like `hook_notice`: the principal, the capability and the destination are re-checked at use, and erasure is explicit.
-- A row is active only while `expires_at > now()` on the database clock. No row is rewritten.

CREATE TABLE notice_grant (
    principal        UUID        NOT NULL,
    capability       TEXT        NOT NULL,
    channel_instance TEXT        NOT NULL,
    conversation_ref TEXT        NOT NULL,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at       TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (principal, capability),
    CONSTRAINT notice_grant_expiry CHECK (expires_at > created_at)
);
CREATE INDEX notice_grant_conv_idx ON notice_grant (channel_instance, conversation_ref);
CREATE INDEX notice_grant_expiry_idx ON notice_grant (expires_at);
