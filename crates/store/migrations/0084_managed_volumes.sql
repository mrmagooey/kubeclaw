-- crates/store/migrations/0084_managed_volumes.sql
--
-- Managed volumes (docs/specs/2026-11-26-v2-managed-volumes.md V1-V6): operator-registered volume classes and the per-principal /
-- per-conversation PVC instances the coordinator provisions for them.
--
-- `volume_class`: `deployment` classes mount the operator's own existing PVC (`claim`, read-only, no instances); `principal` and
-- `conversation` classes describe the PVCs the coordinator creates (`size_mib`, optional `storage_class`, `idle_days`). The name regex
-- is the sandbox one; `size_mib` is bounded here only loosely (the admin route applies the operator ceiling KUBECLAW_VOLUME_MAX_MIB).
CREATE TABLE volume_class (
    name          TEXT PRIMARY KEY CHECK (name ~ '^[a-z0-9]([a-z0-9_-]{0,38}[a-z0-9])?$'),
    scope         TEXT NOT NULL CHECK (scope IN ('deployment', 'principal', 'conversation')),
    size_mib      INTEGER NULL CHECK (size_mib BETWEEN 64 AND 1048576),
    storage_class TEXT NULL,
    idle_days     INTEGER NULL CHECK (idle_days BETWEEN 1 AND 365),
    claim         TEXT NULL,
    description   TEXT NOT NULL DEFAULT '',
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT volume_class_scope_shape CHECK (
        CASE WHEN scope = 'deployment'
             THEN claim IS NOT NULL AND size_mib IS NULL AND storage_class IS NULL AND idle_days IS NULL
             ELSE claim IS NULL AND size_mib IS NOT NULL AND idle_days IS NOT NULL
        END)
);

-- `managed_volume`: one PVC per (class, principal[, conversation]). `conversation_id` is deliberately NOT a foreign key (as for
-- `warm_sandbox`): erase deletes the conversation in the transaction that marks these rows `erasing`, and a row must outlive it until
-- its PVC is confirmed gone. `class` is RESTRICT: a class with instances cannot be deleted. The live unique index ignores `erasing`
-- rows, so a fresh volume may be created while the old PVC is still being deleted.
CREATE TABLE managed_volume (
    id              UUID PRIMARY KEY,
    class           TEXT NOT NULL REFERENCES volume_class (name) ON DELETE RESTRICT,
    scope           TEXT NOT NULL CHECK (scope IN ('principal', 'conversation')),
    principal       UUID NOT NULL,
    conversation_id UUID NULL,
    pvc_name        TEXT NOT NULL UNIQUE,
    size_mib        INTEGER NOT NULL,
    state           TEXT NOT NULL CHECK (state IN ('ready', 'busy', 'erasing')),
    owner_instance  UUID NULL,
    lease_until     TIMESTAMPTZ NULL,
    -- NULL until the creator has confirmed the PVC exists (`mark_provisioned`); an unprovisioned row is never released to `ready`.
    provisioned_at  TIMESTAMPTZ NULL,
    stop_reason     TEXT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_used_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT managed_volume_scope_key CHECK ((scope = 'principal') = (conversation_id IS NULL))
);
CREATE UNIQUE INDEX managed_volume_live_idx ON managed_volume (class, principal, conversation_id) NULLS NOT DISTINCT WHERE state <> 'erasing';
CREATE INDEX managed_volume_principal_idx ON managed_volume (principal);
CREATE INDEX managed_volume_conversation_idx ON managed_volume (conversation_id) WHERE conversation_id IS NOT NULL;
CREATE INDEX managed_volume_lease_idx ON managed_volume (lease_until) WHERE state = 'busy';

-- Declared mounts: `[{class, path, read_only?}]`, validated by the admin routes; NULL = none.
ALTER TABLE tool_manifest ADD COLUMN volumes JSONB NULL;
ALTER TABLE sandbox_manifest ADD COLUMN volumes JSONB NULL;
COMMENT ON COLUMN tool_manifest.volumes IS 'managed volume mounts ([{class, path, read_only?}]); NULL = none';
COMMENT ON COLUMN sandbox_manifest.volumes IS 'managed volume mounts ([{class, path, read_only?}]); NULL = none';
