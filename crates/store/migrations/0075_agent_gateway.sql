-- docs/specs/2026-11-23-v2-gateway-agent-runs.md G10: who started a run. `model` = the parent model's run_agent / start_agent
-- call (every existing row); `capability` = a capability through POST /v1/agent-runs, with `started_via` = 'capability:<name>'.
-- The CHECK constraints are added NOT VALID and validated afterwards: VALIDATE takes only a SHARE UPDATE EXCLUSIVE lock, so a large
-- agent_run table is not held under a long ACCESS EXCLUSIVE lock while it is scanned.
ALTER TABLE agent_run ADD COLUMN started_by TEXT NOT NULL DEFAULT 'model';
ALTER TABLE agent_run ADD COLUMN started_via TEXT NULL;
ALTER TABLE agent_run ADD CONSTRAINT agent_run_started_by_check CHECK (started_by IN ('model', 'capability')) NOT VALID;
ALTER TABLE agent_run ADD CONSTRAINT agent_run_started_via_check CHECK (started_via IS NULL OR started_via LIKE 'capability:_%') NOT VALID;
ALTER TABLE agent_run ADD CONSTRAINT agent_run_started_via_consistent CHECK ((started_by = 'capability') = (started_via IS NOT NULL)) NOT VALID;
ALTER TABLE agent_run VALIDATE CONSTRAINT agent_run_started_by_check;
ALTER TABLE agent_run VALIDATE CONSTRAINT agent_run_started_via_check;
ALTER TABLE agent_run VALIDATE CONSTRAINT agent_run_started_via_consistent;
