-- Egress visibility (cycle E1): denied or failed outbound attempts the broker reports, and the registry that attributes them.
--
-- egress_workload: one row per tool Job (job_id is the id the Job and its broker token's `workload` carry; for a background task it is the
-- task id), written BEFORE the Job is created so an event can be attributed to the user, turn, call and tool that made it.
CREATE TABLE egress_workload (
    job_id        UUID PRIMARY KEY,
    principal     UUID NOT NULL,
    turn_id       TEXT,
    call_id       TEXT,
    tool          TEXT,
    task_id       UUID,
    agent_run_id  UUID,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX egress_workload_principal_idx ON egress_workload (principal);
CREATE INDEX egress_workload_created_idx ON egress_workload (created_at);
CREATE INDEX egress_workload_turn_idx ON egress_workload (turn_id);

-- egress_event: aggregated, one row per (source, scope, entry, dest, reason). `scope` is the attribution key: `job:<uuid>` (a registered
-- workload), else `workload:<id>` (an event that names a workload with no row yet), else `turn:<id>`, else `principal:<uuid>`, else
-- `unattributed`. At most 50 distinct (entry, dest, reason) rows per job or turn scope and 10000 in `unattributed` and `workload:*`
-- together; more are folded into one row with entry '*', dest '*' and reason 'other'. No foreign keys: an event outlives its job;
-- principal erase deletes by `principal`.
CREATE TABLE egress_event (
    id            BIGSERIAL PRIMARY KEY,
    source        TEXT NOT NULL CHECK (source IN ('broker', 'cni')),
    scope         TEXT NOT NULL,
    entry         TEXT NOT NULL,
    dest          TEXT NOT NULL,
    reason        TEXT NOT NULL,
    workload      TEXT,
    principal     UUID,
    job_id        UUID,
    turn_id       TEXT,
    call_id       TEXT,
    tool          TEXT,
    task_id       UUID,
    agent_run_id  UUID,
    count         BIGINT NOT NULL CHECK (count >= 1),
    first_seen    TIMESTAMPTZ NOT NULL,
    last_seen     TIMESTAMPTZ NOT NULL,
    CONSTRAINT egress_event_key UNIQUE (source, scope, entry, dest, reason)
);
-- text_pattern_ops: serves both `scope = x` and the `scope LIKE 'workload:%'` count of the unattributed budget.
CREATE INDEX egress_event_scope_idx ON egress_event (scope text_pattern_ops);
CREATE INDEX egress_event_principal_idx ON egress_event (principal, last_seen DESC);
CREATE INDEX egress_event_turn_idx ON egress_event (turn_id) WHERE turn_id IS NOT NULL;
CREATE INDEX egress_event_last_seen_idx ON egress_event (last_seen);
-- The workload sweep keeps a row while an event still names it (by job_id, or by workload for an event stored before the registration).
CREATE INDEX egress_event_job_idx ON egress_event (job_id) WHERE job_id IS NOT NULL;
CREATE INDEX egress_event_workload_idx ON egress_event (workload) WHERE workload IS NOT NULL;
