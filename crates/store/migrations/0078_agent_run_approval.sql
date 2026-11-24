-- docs/specs/2026-11-24-v2-agent-run-approvals.md P6, P8, P12, P17: a background run whose tool call needs approval parks durably.
-- `waiting` is a non-terminal status with NO owner and NO lease (both columns are already nullable); nothing claims, renews or
-- recovers it. `parked_call` holds the one parked call ({approval_id, tool_use_id, tool, canonical_args, arguments_sha256, reasons,
-- rewritten_by}); `approvals` counts the parks of the run (written only by the park transaction) and feeds the execution number.
ALTER TABLE agent_run DROP CONSTRAINT agent_run_status_check;
ALTER TABLE agent_run ADD CONSTRAINT agent_run_status_check
    CHECK (status IN ('pending', 'running', 'waiting', 'completed', 'max_iterations', 'context_exhausted',
                      'timed_out', 'cancelled', 'failed'));
ALTER TABLE agent_run ADD COLUMN approvals INT NOT NULL DEFAULT 0;
ALTER TABLE agent_run ADD COLUMN parked_call JSONB;
-- P1, P2: whether an approval could be answered for this run, decided ONCE at admission (`via` is none and the parent turn has a user);
-- a restart takes it from the row and never recomputes it.
ALTER TABLE agent_run ADD COLUMN approval_reachable BOOLEAN NOT NULL DEFAULT false;

-- `agent_run_id` labels a request raised inside a run (nullable lineage; ON DELETE SET NULL, so erasure cancels the pending ones
-- explicitly first). `parked` is the durability discriminator: only a parked row survives a coordinator restart.
ALTER TABLE approval_request ADD COLUMN agent_run_id UUID REFERENCES agent_run (id) ON DELETE SET NULL;
ALTER TABLE approval_request ADD COLUMN parked BOOLEAN NOT NULL DEFAULT false;
-- The plain index stays: the ON DELETE SET NULL scan of the FK and the `agent_run_id = ANY(..)` cancels need every state, which the
-- partial unique index below does not cover.
CREATE INDEX approval_request_agent_run_idx ON approval_request (agent_run_id);
-- One pending parked request per run: a run parks on one approval at a time.
CREATE UNIQUE INDEX approval_request_parked_pending_run_uq ON approval_request (agent_run_id) WHERE parked AND state = 'pending';
CREATE INDEX approval_request_parked_pending_idx ON approval_request (expires_at) WHERE parked AND state = 'pending';
