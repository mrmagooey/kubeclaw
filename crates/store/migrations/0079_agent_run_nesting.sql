-- docs/specs/2026-11-24-v2-nested-agent-runs.md N2, N6: a run started by a run records its depth and its parent.
-- `run_depth` is 0 for a top-level run and the caller's depth + 1 for a child. `parent_run_id` is the calling run (NULL for a
-- top-level run, and for a child whose parent was erased: ON DELETE SET NULL, so erasure never needs to order parent before child).
ALTER TABLE agent_run ADD COLUMN run_depth INT NOT NULL DEFAULT 0 CHECK (run_depth >= 0);
ALTER TABLE agent_run ADD COLUMN parent_run_id UUID REFERENCES agent_run (id) ON DELETE SET NULL;
-- The ON DELETE SET NULL scan of the FK needs it.
CREATE INDEX agent_run_parent_idx ON agent_run (parent_run_id) WHERE parent_run_id IS NOT NULL;
