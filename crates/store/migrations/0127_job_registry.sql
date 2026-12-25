-- Live-Job registry: `egress_workload` also records when a Job ended and the address and uid of its pod, so a broker token held by a Job
-- can be checked against the Job being alive. Additive and nullable; no row is rewritten. A row is live while `ended_at` is NULL.
ALTER TABLE egress_workload
    ADD COLUMN ended_at timestamptz NULL,
    ADD COLUMN pod_ip   inet        NULL,
    ADD COLUMN pod_uid  text        NULL;
CREATE INDEX egress_workload_live_idx ON egress_workload (created_at) WHERE ended_at IS NULL;
