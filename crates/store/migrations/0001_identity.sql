-- crates/store/migrations/0001_identity.sql
CREATE EXTENSION IF NOT EXISTS pgcrypto;  -- for gen_random_uuid()

-- "user" and "group" are reserved words in SQL; they are double-quoted
-- everywhere they appear so Postgres treats them as identifiers.
CREATE TABLE "user" (
    id            UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    username      TEXT NOT NULL UNIQUE,
    email         TEXT,
    status        TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'disabled')),
    -- Not in the spec's short-form schema (§4.1), but required to satisfy
    -- "local accounts (argon2) only" (§8): a local account's password hash
    -- has to live somewhere, and there is no other table for it. NULL for
    -- users who only ever authenticate via an `identity` row (OIDC, or a
    -- channel-native id) and have no local password.
    password_hash TEXT
);

-- One table for both OIDC subjects and channel-native ids, e.g.
-- ('oidc:okta', '<sub>') or ('channel:slack-prod', 'U123'). Composite PK
-- means "this external identity maps to exactly one user" is enforced by
-- the database, not application code.
CREATE TABLE identity (
    provider TEXT NOT NULL,
    subject  TEXT NOT NULL,
    user_id  UUID NOT NULL REFERENCES "user"(id) ON DELETE CASCADE,
    PRIMARY KEY (provider, subject)
);

CREATE INDEX identity_user_id_idx ON identity(user_id);

CREATE TABLE "group" (
    id   UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    name TEXT NOT NULL UNIQUE
);

CREATE TABLE group_member (
    group_id UUID NOT NULL REFERENCES "group"(id) ON DELETE CASCADE,
    user_id  UUID NOT NULL REFERENCES "user"(id) ON DELETE CASCADE,
    PRIMARY KEY (group_id, user_id)
);
