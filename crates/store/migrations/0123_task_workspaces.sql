-- crates/store/migrations/0123_task_workspaces.sql
--
-- docs/specs/2026-12-23-v2-task-workspaces.md TW5, TW6, TW8, TW13, TW17: task-scoped warm sandboxes and managed volumes.
-- `task_id` is deliberately NOT a foreign key (as `conversation_id`): the task-end sweeps end rows whose task is not running or no longer exists.

-- (1) Warm sandboxes: the task joins the key.
ALTER TABLE warm_sandbox ADD COLUMN task_id UUID NULL;
DROP INDEX warm_sandbox_live_idx;
CREATE UNIQUE INDEX warm_sandbox_live_idx
    ON warm_sandbox (sandbox, principal, conversation_id, task_id) NULLS NOT DISTINCT WHERE state <> 'stopping';
CREATE INDEX warm_sandbox_task_idx ON warm_sandbox (task_id) WHERE task_id IS NOT NULL;

-- (2) The generation counter: a nullable column cannot be part of a primary key, so the key moves to a unique index and the table gets a surrogate key.
ALTER TABLE warm_sandbox_scope ADD COLUMN task_id UUID NULL;
ALTER TABLE warm_sandbox_scope DROP CONSTRAINT warm_sandbox_scope_pkey;
ALTER TABLE warm_sandbox_scope ADD COLUMN id UUID NOT NULL DEFAULT gen_random_uuid();
ALTER TABLE warm_sandbox_scope ADD CONSTRAINT warm_sandbox_scope_pkey PRIMARY KEY (id);
CREATE UNIQUE INDEX warm_sandbox_scope_key_idx
    ON warm_sandbox_scope (sandbox, principal, conversation_id, task_id) NULLS NOT DISTINCT;
CREATE INDEX warm_sandbox_scope_task_idx ON warm_sandbox_scope (task_id) WHERE task_id IS NOT NULL;

-- (3) Volume classes: scope `task`, a retention window after the task ends, and no idle_days for a task class.
ALTER TABLE volume_class ADD COLUMN retain_seconds INTEGER NOT NULL DEFAULT 0 CHECK (retain_seconds BETWEEN 0 AND 86400);
ALTER TABLE volume_class DROP CONSTRAINT volume_class_scope_check;
ALTER TABLE volume_class ADD CONSTRAINT volume_class_scope_check CHECK (scope IN ('deployment', 'principal', 'conversation', 'task'));
ALTER TABLE volume_class DROP CONSTRAINT volume_class_scope_shape;
ALTER TABLE volume_class ADD CONSTRAINT volume_class_scope_shape CHECK (
    CASE WHEN scope = 'deployment'
         THEN claim IS NOT NULL AND size_mib IS NULL AND storage_class IS NULL AND idle_days IS NULL
         WHEN scope = 'task'
         THEN claim IS NULL AND size_mib IS NOT NULL AND idle_days IS NULL
         ELSE claim IS NULL AND size_mib IS NOT NULL AND idle_days IS NOT NULL
    END);
ALTER TABLE volume_class ADD CONSTRAINT volume_class_retain_shape CHECK (scope = 'task' OR retain_seconds = 0);

-- (4) Managed volumes: the task joins the key, and a warm pod can hold the volume for its life.
ALTER TABLE managed_volume ADD COLUMN task_id UUID NULL;
ALTER TABLE managed_volume ADD COLUMN holder_warm_id UUID NULL;
ALTER TABLE managed_volume DROP CONSTRAINT managed_volume_scope_check;
ALTER TABLE managed_volume ADD CONSTRAINT managed_volume_scope_check CHECK (scope IN ('principal', 'conversation', 'task'));
ALTER TABLE managed_volume DROP CONSTRAINT managed_volume_scope_key;
ALTER TABLE managed_volume ADD CONSTRAINT managed_volume_scope_key CHECK (
    CASE scope
         WHEN 'principal'    THEN conversation_id IS NULL     AND task_id IS NULL
         WHEN 'conversation' THEN conversation_id IS NOT NULL AND task_id IS NULL
         ELSE                     conversation_id IS NOT NULL AND task_id IS NOT NULL
    END);
ALTER TABLE managed_volume ADD CONSTRAINT managed_volume_holder_shape CHECK (
    holder_warm_id IS NULL
    OR (owner_instance IS NULL AND lease_until IS NULL AND state IN ('busy', 'erasing')));
DROP INDEX managed_volume_live_idx;
CREATE UNIQUE INDEX managed_volume_live_idx
    ON managed_volume (class, principal, conversation_id, task_id) NULLS NOT DISTINCT WHERE state <> 'erasing';
CREATE INDEX managed_volume_task_idx ON managed_volume (task_id) WHERE task_id IS NOT NULL;
CREATE INDEX managed_volume_holder_idx ON managed_volume (holder_warm_id) WHERE holder_warm_id IS NOT NULL;
