-- docs/specs/2026-11-23-v2-gateway-agent-runs.md G10: who started a run. `model` = the parent model's run_agent / start_agent
-- call (every existing row); `capability` = a capability through POST /v1/agent-runs, with `started_via` = 'capability:<name>'.
ALTER TABLE agent_run ADD COLUMN started_by TEXT NOT NULL DEFAULT 'model' CHECK (started_by IN ('model', 'capability'));
ALTER TABLE agent_run ADD COLUMN started_via TEXT NULL CHECK (started_via IS NULL OR started_via LIKE 'capability:_%');
ALTER TABLE agent_run ADD CONSTRAINT agent_run_started_via_consistent CHECK ((started_by = 'capability') = (started_via IS NOT NULL));
