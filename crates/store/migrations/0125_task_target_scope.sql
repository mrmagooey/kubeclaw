-- docs/specs/2026-12-24-v2-task-target-scope.md TS4, TS6, TS8: the target scope of an engagement, set once on a capability task and copied to the tasks started under a scoped run.
-- target_scope: the canonical scope {"targets": [...]} (at most 16 targets; the exact 2048-byte limit is enforced by the parser on the compact form); target_scope_root: the capability task the scope was first set on. Both set or both null.
-- The size bound of the CHECK is a coarse backstop: octet_length of the jsonb text counts the space PostgreSQL adds after every ':' and ',', so a compact scope within the exact limit can render longer than 2048 bytes.
ALTER TABLE task ADD COLUMN target_scope JSONB NULL;
ALTER TABLE task ADD COLUMN target_scope_root UUID NULL;
ALTER TABLE task ADD CONSTRAINT task_target_scope_shape CHECK (
    (target_scope IS NULL AND target_scope_root IS NULL)
    OR (target_scope IS NOT NULL AND target_scope_root IS NOT NULL
        AND jsonb_typeof(target_scope) = 'object'
        AND jsonb_typeof(target_scope -> 'targets') = 'array'
        AND jsonb_array_length(target_scope -> 'targets') BETWEEN 1 AND 16
        AND octet_length(target_scope::text) <= 4096));
CREATE INDEX task_target_scope_root_idx ON task (target_scope_root) WHERE target_scope_root IS NOT NULL;

-- A scope never changes once set, and is only ever first set on the task that becomes its root. A copy is written by INSERT (from the row the insert names), never by UPDATE.
CREATE OR REPLACE FUNCTION task_target_scope_immutable() RETURNS trigger AS $$
BEGIN
  IF OLD.target_scope IS NOT NULL THEN
    RAISE EXCEPTION 'task.target_scope is immutable once set' USING ERRCODE = '23514';
  END IF;
  IF NEW.target_scope IS NOT NULL AND NEW.target_scope_root IS DISTINCT FROM OLD.id THEN
    RAISE EXCEPTION 'a target scope is first set on its root task' USING ERRCODE = '23514';
  END IF;
  RETURN NEW;
END $$ LANGUAGE plpgsql;

CREATE TRIGGER task_target_scope_immutable BEFORE UPDATE OF target_scope, target_scope_root ON task
  FOR EACH ROW
  WHEN (OLD.target_scope IS NOT NULL OR OLD.target_scope_root IS NOT NULL
        OR NEW.target_scope IS NOT NULL OR NEW.target_scope_root IS NOT NULL)
  EXECUTE FUNCTION task_target_scope_immutable();

COMMENT ON COLUMN task.target_scope IS 'canonical target scope of the engagement; null = unscoped; immutable once set';
COMMENT ON COLUMN task.target_scope_root IS 'the capability task the scope was first set on; names the per-task NetworkPolicy';
