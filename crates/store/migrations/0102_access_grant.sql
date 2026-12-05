-- crates/store/migrations/0102_access_grant.sql
-- docs/specs/2026-12-05-v2-delegated-access.md D1, D2, D11, D13: a grant lets a named delegate user see (and, for approvals_decide, decide)
-- a named target user's data. Delegate and target go with their user rows (principal erase deletes the grants explicitly); `granted_by`
-- and `revoked_by` are plain references: erasure keeps the user row as a tombstone, so they stay valid and the history stays.
CREATE TABLE access_grant (
    id          UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    delegate_id UUID NOT NULL REFERENCES "user"(id) ON DELETE CASCADE,
    target_id   UUID NOT NULL REFERENCES "user"(id) ON DELETE CASCADE,
    scopes      TEXT[] NOT NULL,
    granted_by  UUID NOT NULL REFERENCES "user"(id),
    reason      TEXT NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at  TIMESTAMPTZ NULL,
    revoked_at  TIMESTAMPTZ NULL,
    revoked_by  UUID NULL REFERENCES "user"(id),
    CONSTRAINT access_grant_distinct_users CHECK (delegate_id <> target_id),
    CONSTRAINT access_grant_grantor_not_delegate CHECK (granted_by <> delegate_id),
    CONSTRAINT access_grant_scopes_known CHECK (
        cardinality(scopes) > 0
        AND scopes <@ ARRAY['approvals_read', 'approvals_decide', 'activity', 'runs_read', 'usage_read', 'audit_read']::text[]
    ),
    CONSTRAINT access_grant_reason_nonempty CHECK (reason <> '')
);
-- D13: one unrevoked row per pair (an expired one is revoked by `create` before its replacement is inserted).
CREATE UNIQUE INDEX access_grant_one_unrevoked ON access_grant (delegate_id, target_id) WHERE revoked_at IS NULL;
CREATE INDEX access_grant_by_delegate ON access_grant (delegate_id, created_at DESC);
CREATE INDEX access_grant_by_target ON access_grant (target_id, created_at DESC);

-- D11: an integration user (a service account run by a person) is labelled and can never be a delegate.
ALTER TABLE "user" ADD COLUMN integration BOOLEAN NOT NULL DEFAULT false;
