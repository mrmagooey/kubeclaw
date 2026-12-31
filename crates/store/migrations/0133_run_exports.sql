-- Run file export (docs/specs/2026-12-30-v2-run-file-export.md 8.5): metadata of the files a warm-sandbox call leaves under /work/out
-- and the coordinator moves to an S3-compatible bucket. The bytes live in the bucket; this row is the index, the cap ledger and the
-- state machine (uploading -> ready -> erasing -> row deleted).
CREATE TABLE run_export (
    id              UUID PRIMARY KEY,
    -- No foreign keys, as conversation_id elsewhere: task rows are never deleted, and run retention marks its exports itself.
    anchor_task     UUID NULL,
    anchor_run      UUID NULL,
    anchor_turn     TEXT NULL,
    capability      TEXT NULL,
    principal       UUID NOT NULL,
    conversation_id UUID NULL,
    run_id          UUID NULL,
    sandbox         TEXT NOT NULL,
    path            TEXT NOT NULL,
    size            BIGINT NOT NULL CHECK (size >= 0),
    sha256          BYTEA NULL CHECK (sha256 IS NULL OR length(sha256) = 32),
    object_key      TEXT NOT NULL UNIQUE,
    upload_id       TEXT NULL,
    state           TEXT NOT NULL CHECK (state IN ('uploading', 'ready', 'erasing')),
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    committed_at    TIMESTAMPTZ NULL,
    -- The retention sweep's backoff for a row whose object could not be removed: failures so far and the earliest next attempt.
    sweep_attempts  INT NOT NULL DEFAULT 0,
    sweep_after     TIMESTAMPTZ NULL,
    CONSTRAINT run_export_one_anchor CHECK (num_nonnulls(anchor_task, anchor_run, anchor_turn) = 1),
    CONSTRAINT run_export_turn_shape CHECK (anchor_turn IS NULL OR (capability IS NULL AND run_id IS NULL)),
    CONSTRAINT run_export_ready_shape CHECK (state <> 'ready' OR (sha256 IS NOT NULL AND committed_at IS NOT NULL))
);

CREATE INDEX run_export_anchor_task_idx ON run_export (anchor_task);
CREATE INDEX run_export_anchor_run_idx ON run_export (anchor_run);
CREATE INDEX run_export_anchor_turn_idx ON run_export (anchor_turn);
CREATE INDEX run_export_principal_state_idx ON run_export (principal, state);
CREATE INDEX run_export_conversation_idx ON run_export (conversation_id);
CREATE INDEX run_export_state_created_idx ON run_export (state, created_at);

-- Set while a call moves its files out of the pod (8.3 step 4); cleared at release.
ALTER TABLE warm_sandbox ADD COLUMN moving_until TIMESTAMPTZ NULL;

-- A sandbox manifest may opt out of export (default true); stored by column like the rest of the manifest.
ALTER TABLE sandbox_manifest ADD COLUMN export BOOLEAN NOT NULL DEFAULT true;

-- The export audit rows (10.3) use the verbs `write` (a committed export) and `delete` beside `read`.
ALTER TABLE authz_audit DROP CONSTRAINT authz_audit_verb_check;
ALTER TABLE authz_audit ADD CONSTRAINT authz_audit_verb_check
    CHECK (verb IN ('invoke', 'read', 'admin', 'write', 'delete')) NOT VALID;
ALTER TABLE authz_audit VALIDATE CONSTRAINT authz_audit_verb_check;
