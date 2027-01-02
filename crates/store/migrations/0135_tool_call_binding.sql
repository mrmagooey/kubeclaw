-- docs/specs/2027-01-01-v2-task-bound-tool-calls.md: a direct tool call may be bound to a running capability task. The call stays the
-- key user's (principal); subject_principal is the bound task's user, for erase, the API cap, the start quotas and attribution. The
-- bound task's capability and external id are snapshots for the views (the task row may be scrubbed or purged later).
ALTER TABLE agent_run ADD COLUMN subject_principal UUID REFERENCES "user"(id) ON DELETE CASCADE;
-- No foreign key: task rows are scrubbed and purged on their own schedule, and the binding is a record of the call, not a live link.
ALTER TABLE agent_run ADD COLUMN bound_task_id UUID;
ALTER TABLE agent_run ADD COLUMN bound_task_capability TEXT;
ALTER TABLE agent_run ADD COLUMN bound_task_external_id TEXT;
ALTER TABLE agent_run ADD CONSTRAINT agent_run_binding_shape CHECK (
    (subject_principal IS NULL) = (bound_task_id IS NULL)
    AND (bound_task_id IS NULL) = (bound_task_capability IS NULL)
    AND (bound_task_id IS NULL) = (bound_task_external_id IS NULL)
    AND (bound_task_id IS NULL OR started_by = 'api'));
CREATE INDEX agent_run_subject_idx ON agent_run (subject_principal) WHERE subject_principal IS NOT NULL;
CREATE INDEX agent_run_bound_task_idx ON agent_run (bound_task_id) WHERE bound_task_id IS NOT NULL;
