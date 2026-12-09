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

-- egress_event: aggregated, one row per (source, scope, entry, dest, reason). `scope` is the attribution key: `job:<uuid>`, else
-- `turn:<id>`, else `principal:<uuid>`, else `unattributed`. At most 50 distinct (dest, reason) rows per job or turn scope and 10000 in
-- `unattributed`; more are folded into one row with entry '*', dest '*' and reason 'other'. No foreign keys: an event outlives its job;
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
CREATE INDEX egress_event_scope_idx ON egress_event (scope);
CREATE INDEX egress_event_principal_idx ON egress_event (principal) WHERE principal IS NOT NULL;
CREATE INDEX egress_event_last_seen_idx ON egress_event (last_seen);
-- The backfill's lookup: events stored before their workload row existed.
CREATE INDEX egress_event_unattributed_workload_idx ON egress_event (workload) WHERE job_id IS NULL AND workload IS NOT NULL;
