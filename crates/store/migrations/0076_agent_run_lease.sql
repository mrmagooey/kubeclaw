-- docs/specs/2026-11-23-v2-agent-run-leases.md L3: every running agent_run row has an owner process and a lease.
-- NULL on pending and ended rows, and on running rows written before this migration (the coordinator is stopped while it
-- applies, Deployment strategy Recreate, so such a row belongs to a dead process and is recovered at once).
ALTER TABLE agent_run ADD COLUMN owner_instance UUID NULL;
ALTER TABLE agent_run ADD COLUMN lease_until TIMESTAMPTZ NULL;
CREATE INDEX agent_run_running_lease_idx ON agent_run (lease_until) WHERE status = 'running';
