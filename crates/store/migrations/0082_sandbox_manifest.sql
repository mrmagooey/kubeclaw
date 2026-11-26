-- crates/store/migrations/0082_sandbox_manifest.sql
--
-- Sandbox exec (docs/specs/2026-11-26-v2-sandbox-exec.md S1): an operator-registered sandbox the model may run commands in
-- (`kubeclaw/sandbox_exec`). A separate object from `tool_manifest`, with its own admin permission (`admin:sandboxes`) and its own
-- policy resource kind (`sandbox:<name>`).
--
-- The image CHECK is the same exact digest pattern tool_manifest carries since 0018. The constraint keeps the auto-generated
-- name (`sandbox_manifest_image_check`) so the e2e harness can widen it BY NAME in its throwaway database to admit locally
-- built `:e2e` images, as it does for `tool_manifest_image_check`; the shipped constraint stays strict.
--
-- `commands`, `limits` and `run_as` are validated, defaulted and normalised by the admin route (crates/coordinator/src/admin/
-- sandbox_routes.rs); the store keeps what it is given.
CREATE TABLE sandbox_manifest (
    name          TEXT PRIMARY KEY CHECK (name ~ '^[a-z0-9]([a-z0-9_-]{0,38}[a-z0-9])?$'),
    image         TEXT NOT NULL CHECK (image ~ '^[^\s]+@sha256:[a-f0-9]{64}$'),
    description   TEXT NOT NULL,
    commands      JSONB NOT NULL,
    network       TEXT NOT NULL CHECK (network IN ('none', 'broker', 'profile')),
    credentials   TEXT[] NOT NULL DEFAULT '{}',
    runtime_class TEXT NULL,
    limits        JSONB NOT NULL,
    approval      TEXT NOT NULL CHECK (approval IN ('always', 'never')),
    run_as        JSONB NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);
