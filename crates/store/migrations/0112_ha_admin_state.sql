-- Shared admin state (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D19, HA-D20).
--
-- admin_session: one row per admin login; token_hash is the SHA-256 digest of the bearer token (the token itself is never stored).
-- Issued and expired on the database clock. login_attempt / code_attempt: the login and approval-code limiters. registry_generation: a
-- single counter every registry write bumps, polled by each replica to drop its registry-derived caches.
CREATE TABLE admin_session (
    token_hash bytea PRIMARY KEY,
    principal uuid NOT NULL REFERENCES "user"(id) ON DELETE CASCADE,
    issued_at timestamptz NOT NULL,
    expires_at timestamptz NOT NULL
);
CREATE INDEX admin_session_expiry_idx ON admin_session (expires_at);
CREATE INDEX admin_session_principal_idx ON admin_session (principal);

CREATE TABLE login_attempt (
    key text PRIMARY KEY,
    failures int NOT NULL DEFAULT 0,
    in_flight int NOT NULL DEFAULT 0,
    backoff_until timestamptz NOT NULL DEFAULT '-infinity',
    audited boolean NOT NULL DEFAULT false,
    updated_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE code_attempt (
    key text PRIMARY KEY,
    failures timestamptz[] NOT NULL DEFAULT '{}',
    blocked_until timestamptz,
    updated_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE registry_generation (
    id int PRIMARY KEY CHECK (id = 1),
    value bigint NOT NULL
);
INSERT INTO registry_generation VALUES (1, 0);
