-- crates/store/migrations/0004_audit_quota.sql

-- Append-only compliance record (spec §4.3): every authorize() call writes
-- one row, allow AND deny. `principal` is nullable and NOT foreign-keyed to
-- "user" on purpose -- the anonymous principal (spec §4.2) is not a user
-- row at all, and an audit row must never disappear just because the user
-- it names was later deleted.
CREATE TABLE authz_audit (
    id         BIGSERIAL PRIMARY KEY,
    principal  UUID,
    resource   TEXT NOT NULL,
    verb       TEXT NOT NULL CHECK (verb IN ('invoke', 'read', 'admin')),
    verdict    TEXT NOT NULL CHECK (verdict IN ('allow', 'deny')),
    reason     TEXT NOT NULL,
    turn_id    TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX authz_audit_principal_idx ON authz_audit(principal, created_at);

-- One token bucket per principal, and a separate one per channel instance
-- (spec §4.4): a spammy channel must not be able to exhaust the whole
-- install's budget even if every individual principal using it is under
-- quota. Modelled as two independently-keyed row shapes in one table rather
-- than two tables, since both are checked the same way at the same call
-- site. Unlike authz_audit, this is live operational state, so it does
-- cascade-delete with its owner.
CREATE TABLE quota_bucket (
    principal           UUID REFERENCES "user"(id) ON DELETE CASCADE,
    channel_instance_id TEXT REFERENCES channel_instance(id) ON DELETE CASCADE,
    kind                TEXT NOT NULL CHECK (kind IN ('llm_turn', 'tool_invocation')),
    tokens              NUMERIC NOT NULL,
    capacity            NUMERIC NOT NULL,
    refill_per_second   NUMERIC NOT NULL,
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK (principal IS NOT NULL OR channel_instance_id IS NOT NULL)
);

CREATE UNIQUE INDEX quota_bucket_principal_kind_idx
    ON quota_bucket(principal, kind) WHERE channel_instance_id IS NULL;
CREATE UNIQUE INDEX quota_bucket_channel_kind_idx
    ON quota_bucket(channel_instance_id, kind) WHERE principal IS NULL;
