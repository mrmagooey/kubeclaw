-- crates/store/migrations/0042_admin_api_keys.sql
--
-- Admin API keys (forgejo #1): a long-lived, revocable machine credential for the admin API, bound to one user and
-- inheriting exactly that user's grants. Only the SHA-256 of the key is stored (lowercase hex); the plaintext is shown
-- once at creation. `prefix` is the first 8 characters after `kcak_`, kept for display only.

CREATE TABLE admin_api_key (
    id           UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id      UUID NOT NULL REFERENCES "user"(id) ON DELETE CASCADE,
    name         TEXT NOT NULL,
    key_hash     TEXT NOT NULL UNIQUE,
    prefix       TEXT NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at   TIMESTAMPTZ,
    last_used_at TIMESTAMPTZ,
    revoked_at   TIMESTAMPTZ,
    UNIQUE (user_id, name)
);
