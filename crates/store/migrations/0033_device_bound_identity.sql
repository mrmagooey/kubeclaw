-- crates/store/migrations/0033_device_bound_identity.sql
--
-- G7 (docs/specs/2026-10-09-v2-device-bound-identity.md, option A): device-bound channel identity.
--   (a) the `adapter_attested` verification scheme and its protected cap role `attested-ceiling` (seeded EMPTY, analogue of
--       0023: an attested channel starts exactly as restricted as `none`; bind/delete refusal lives in rbac.rs);
--   (b) identity binding state for key-change handling (NULL fingerprint = never pinned = legacy row);
--   (c) one-time link codes (user-initiated device linking).

ALTER TABLE channel_manifest DROP CONSTRAINT channel_manifest_verification_check;
ALTER TABLE channel_manifest ADD CONSTRAINT channel_manifest_verification_check
    CHECK (verification IN ('none','oidc_jwt','matrix_event','signed_webhook','adapter_attested'));
INSERT INTO role (name) VALUES ('attested-ceiling') ON CONFLICT (name) DO NOTHING;

ALTER TABLE identity ADD COLUMN fingerprint  TEXT;
ALTER TABLE identity ADD COLUMN needs_relink BOOLEAN NOT NULL DEFAULT false;
ALTER TABLE identity ADD CONSTRAINT identity_needs_relink_channel_only
    CHECK (NOT needs_relink OR provider LIKE 'channel:%');

CREATE TABLE link_code (
    id                       UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    instance_id              TEXT NOT NULL REFERENCES channel_instance(id) ON DELETE CASCADE,
    target_native_identity   TEXT NOT NULL,
    requester_user_id        UUID NOT NULL REFERENCES "user"(id) ON DELETE CASCADE,
    requested_via            TEXT NOT NULL,
    code_hash                BYTEA NOT NULL,
    attempts                 SMALLINT NOT NULL DEFAULT 0,
    matched_at               TIMESTAMPTZ,
    pending_conversation_ref TEXT,
    created_at               TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at               TIMESTAMPTZ NOT NULL,
    used_at                  TIMESTAMPTZ
);
CREATE UNIQUE INDEX link_code_live_hash_idx ON link_code (instance_id, code_hash) WHERE used_at IS NULL;
CREATE INDEX link_code_requester_idx ON link_code (requester_user_id, created_at);
