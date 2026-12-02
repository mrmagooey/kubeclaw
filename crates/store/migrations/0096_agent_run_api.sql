-- docs/specs/2026-12-02-v2-agent-run-api.md section 7: `api` = a run started through the external agent-run API (POST /v1/agent-runs on the
-- admin listener), with `started_via` NULL. The CHECK is replaced NOT VALID and validated afterwards, as migration 0075 did: the DROP and
-- ADD are brief, and VALIDATE takes only a SHARE UPDATE EXCLUSIVE lock, so a large agent_run table is not held under a long ACCESS
-- EXCLUSIVE lock while it is scanned. agent_run_started_via_check and _consistent need no change.
ALTER TABLE agent_run DROP CONSTRAINT agent_run_started_by_check;
ALTER TABLE agent_run ADD CONSTRAINT agent_run_started_by_check CHECK (started_by IN ('model', 'capability', 'api')) NOT VALID;
ALTER TABLE agent_run VALIDATE CONSTRAINT agent_run_started_by_check;
