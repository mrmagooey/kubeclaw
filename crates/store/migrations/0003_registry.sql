-- crates/store/migrations/0003_registry.sql

-- `image LIKE '%@sha256:%'` is a cheap, deliberately non-exhaustive guard:
-- it does not validate the digest is 64 hex chars, only that someone typed
-- a digest reference rather than a floating tag (`:latest`). Full validation
-- belongs to the manifest JSON Schema (spec §11 deliverable 1), which is a
-- separate crate; this CHECK exists so a raw SQL insert can't bypass it.
CREATE TABLE tool_manifest (
    name             TEXT PRIMARY KEY,
    image            TEXT NOT NULL CHECK (image LIKE '%@sha256:%'),
    description      TEXT NOT NULL,
    args_json_schema JSONB NOT NULL,
    credentials      TEXT[] NOT NULL DEFAULT '{}',
    resources        JSONB NOT NULL DEFAULT '{}',
    timeout_seconds  INTEGER NOT NULL,
    needs_workspace  BOOLEAN NOT NULL DEFAULT false
);

CREATE TABLE capability_manifest (
    name        TEXT PRIMARY KEY,
    image       TEXT NOT NULL CHECK (image LIKE '%@sha256:%'),
    endpoint    TEXT NOT NULL,
    credentials TEXT[] NOT NULL DEFAULT '{}',
    hooks       TEXT[] NOT NULL DEFAULT '{}'
);

CREATE TABLE channel_manifest (
    type              TEXT PRIMARY KEY,
    image             TEXT NOT NULL CHECK (image LIKE '%@sha256:%'),
    credential_mode   TEXT NOT NULL CHECK (credential_mode IN ('brokered', 'local')),
    verified_identity BOOLEAN NOT NULL,
    features          JSONB NOT NULL DEFAULT '{}'
);

CREATE TABLE channel_instance (
    id               TEXT PRIMARY KEY,
    type             TEXT NOT NULL REFERENCES channel_manifest(type),
    config           JSONB NOT NULL DEFAULT '{}',
    credential_ref   TEXT,
    -- The role whose grants act as this instance's ceiling (spec §4.2). A
    -- channel with no ceiling role is, in application logic, the strictest
    -- possible ceiling (grants nothing) -- not the most permissive one.
    ceiling_role_id  UUID REFERENCES role(id)
);
