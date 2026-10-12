-- crates/store/migrations/0034_secret_backends.sql
--
-- External secret backends, dynamic services and per-user credentials
-- (docs/specs/2026-10-10-v2-secret-backends.md section 3).
--
-- NO foreign key from owner_user_id to "user" (spec section 3 writes `references "user"(id)`): a service row and its
-- secret_meta rows must survive the deletion of their owner until the coordinator's reaper has removed the backend
-- secrets (spec 5.6). ON DELETE CASCADE (the style of every other user FK here) would erase the only record of
-- which backend keys to delete; NO ACTION would make a user undeletable while they own a service. The store layer
-- (`service::insert_service`) enforces that the owner exists AT INSERT TIME instead.

CREATE TABLE service (
    id                  UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    name                TEXT        NOT NULL,
    owner_user_id       UUID,                       -- NULL = operator service / template
    scope               TEXT        NOT NULL,
    host                TEXT        NOT NULL,
    port                INTEGER     NOT NULL,
    path_prefix         TEXT        NOT NULL DEFAULT '',
    position            JSONB       NOT NULL,
    shared_secret       TEXT,                       -- scope 'shared': secret_meta.key (owner NULL)
    status              TEXT        NOT NULL,
    origin_instance     TEXT,
    origin_conversation TEXT,
    created_by          TEXT        NOT NULL,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT service_name_check CHECK (name ~ '^[a-z0-9][a-z0-9-]{0,62}$'),
    CONSTRAINT service_scope_check CHECK (scope IN ('shared', 'per_user')),
    CONSTRAINT service_host_check CHECK (host <> '' AND host = lower(host)),
    CONSTRAINT service_port_check CHECK (port BETWEEN 1 AND 65535),
    CONSTRAINT service_path_prefix_check CHECK (
        path_prefix = '' OR (path_prefix LIKE '/%' AND path_prefix !~ '[?#[:space:]]')
    ),
    CONSTRAINT service_position_check CHECK (
        jsonb_typeof(position) = 'object' AND position ->> 'type' IN ('bearer', 'header', 'basic', 'body')
    ),
    CONSTRAINT service_status_check CHECK (status IN ('pending', 'active', 'rejected', 'disabled', 'deleting')),
    CONSTRAINT service_owner_implies_per_user CHECK (owner_user_id IS NULL OR scope = 'per_user'),
    CONSTRAINT service_shared_secret_iff_shared CHECK ((scope = 'shared') = (shared_secret IS NOT NULL)),
    CONSTRAINT service_owner_name_uq UNIQUE NULLS NOT DISTINCT (owner_user_id, name)
);
CREATE INDEX service_owner_idx ON service (owner_user_id);
CREATE INDEX service_status_idx ON service (status);
CREATE INDEX service_shared_secret_idx ON service (shared_secret) WHERE shared_secret IS NOT NULL;

CREATE TABLE secret_meta (
    owner_user_id UUID,                             -- NULL = shared
    key           TEXT        NOT NULL,             -- user: service uuid; shared: admin-chosen name
    mode          TEXT        NOT NULL,
    external_ref  TEXT,
    version       BIGINT      NOT NULL,
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_by    TEXT        NOT NULL,
    CONSTRAINT secret_meta_key_check CHECK (key ~ '^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$' AND key !~ '\.\.'),
    CONSTRAINT secret_meta_mode_check CHECK (mode IN ('managed', 'external')),
    CONSTRAINT secret_meta_version_check CHECK (version >= 0),
    CONSTRAINT secret_meta_external_iff_ref CHECK ((mode = 'external') = (external_ref IS NOT NULL)),
    CONSTRAINT secret_meta_user_managed_only CHECK (owner_user_id IS NULL OR mode = 'managed'),
    CONSTRAINT secret_meta_owner_key_uq UNIQUE NULLS NOT DISTINCT (owner_user_id, key)
);
