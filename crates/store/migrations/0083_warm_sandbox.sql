-- crates/store/migrations/0083_warm_sandbox.sql
--
-- Warm sandboxes (docs/specs/2026-11-26-v2-warm-sandboxes.md W1, W5, W9): one long-lived sandbox pod per (sandbox, principal,
-- conversation), tracked by `warm_sandbox` rows with a lease like `agent_run`.
--
-- `sandbox_manifest.warm` is `{idle_seconds, max_seconds}` (validated and defaulted by the admin route); NULL = per-call (cycle 2).
-- `approval` gains `first_use` (W9); the CHECK keeps its auto-generated name.
ALTER TABLE sandbox_manifest ADD COLUMN warm JSONB NULL;
ALTER TABLE sandbox_manifest DROP CONSTRAINT sandbox_manifest_approval_check;
ALTER TABLE sandbox_manifest ADD CONSTRAINT sandbox_manifest_approval_check CHECK (approval IN ('always', 'never', 'first_use'));

-- `conversation_id` is deliberately NOT a foreign key: erase deletes the conversation row in the same transaction that marks these rows
-- `stopping` (reason `erased`), and a row must outlive it until its pod is confirmed gone. `sandbox` is not a foreign key either
-- (a deleted manifest must not strand a running pod).
CREATE TABLE warm_sandbox (
    id                UUID PRIMARY KEY,
    sandbox           TEXT NOT NULL,
    principal         UUID NOT NULL,
    conversation_id   UUID NOT NULL,
    pod_name          TEXT NOT NULL,
    fingerprint       TEXT NOT NULL,
    state             TEXT NOT NULL CHECK (state IN ('starting', 'ready', 'busy', 'stopping')),
    owner_instance    UUID NULL,
    lease_until       TIMESTAMPTZ NULL,
    stop_reason       TEXT NULL,
    created_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_used_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at        TIMESTAMPTZ NOT NULL,
    generation        INT NOT NULL,
    approved_commands TEXT[] NOT NULL DEFAULT '{}'
);
CREATE UNIQUE INDEX warm_sandbox_live_idx ON warm_sandbox (sandbox, principal, conversation_id) WHERE state <> 'stopping';
CREATE INDEX warm_sandbox_principal_idx ON warm_sandbox (principal);
CREATE INDEX warm_sandbox_conversation_idx ON warm_sandbox (conversation_id);
CREATE INDEX warm_sandbox_lease_idx ON warm_sandbox (lease_until) WHERE state IN ('starting', 'busy');

-- The generation counter outlives the row (W5, W10): a row deleted after idle expiry must not reset it, so the next start is
-- generation > 1 and the model is told its files are gone.
CREATE TABLE warm_sandbox_scope (
    sandbox         TEXT NOT NULL,
    principal       UUID NOT NULL,
    conversation_id UUID NOT NULL,
    generation      INT NOT NULL,
    touched_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (sandbox, principal, conversation_id)
);
CREATE INDEX warm_sandbox_scope_touched_idx ON warm_sandbox_scope (touched_at);
