-- crates/store/migrations/0070_approval_request.sql
--
-- Structured tool-call approvals (docs/specs/2026-11-20-v2-structured-approvals.md sections 3 and 4.1): one row per
-- approval whose prompt was delivered. The arguments are never stored, only their SHA-256 (lowercase hex). No foreign
-- key on `principal`, matching `authz_audit`, so erasing a user never blocks on or cascades into the approval history.

CREATE TABLE approval_request (
    id               UUID PRIMARY KEY,
    principal        UUID NOT NULL,
    turn_id          TEXT NOT NULL,
    channel_instance TEXT NOT NULL,
    conversation_ref TEXT NOT NULL,
    tool             TEXT NOT NULL,
    source           JSONB NOT NULL,
    reasons          JSONB NOT NULL,
    rewritten_by     TEXT,
    arguments_sha256 TEXT NOT NULL,
    state            TEXT NOT NULL DEFAULT 'pending'
                     CHECK (state IN ('pending', 'approved', 'denied', 'expired', 'cancelled')),
    resolution       TEXT
                     CHECK (resolution IN ('channel', 'api', 'admin', 'timeout', 'turn_cancelled', 'record_failed', 'coordinator_restart')),
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at       TIMESTAMPTZ NOT NULL,
    decided_at       TIMESTAMPTZ
);

CREATE INDEX approval_request_principal_created_idx ON approval_request (principal, created_at DESC, id DESC);
CREATE INDEX approval_request_created_idx ON approval_request (created_at DESC, id DESC);
CREATE INDEX approval_request_pending_idx ON approval_request (state) WHERE state = 'pending';

-- Only a key created with `approvals: true` may use `/v1/approvals*` (spec section 3).
ALTER TABLE admin_api_key ADD COLUMN approvals BOOLEAN NOT NULL DEFAULT false;
