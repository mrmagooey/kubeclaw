-- Coordinator replica identity (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D3, HA-D4).
--
-- coordinator_instance: one row per coordinator process, keyed by the id the process generates at start. The row is written only AFTER the
-- process holds its instance advisory lock (HA-D4), so a row is never visible before its lock is held. A replica is alive while
-- `stopped_at IS NULL AND last_seen_at > now() - 15 s`; `last_seen_at` is refreshed every 5 s. Rows are pruned after 7 days.
CREATE TABLE coordinator_instance (
    id             UUID PRIMARY KEY,
    pod_name       TEXT NOT NULL,
    pod_ip         TEXT NOT NULL,
    gateway_port   INT NOT NULL,
    admin_port     INT NOT NULL,
    grpc_port      INT NOT NULL,
    tls            BOOLEAN NOT NULL,
    binary_version TEXT NOT NULL,
    schema_version INT NOT NULL,
    mode           TEXT NOT NULL CHECK (mode IN ('single', 'active')),
    started_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    ready_since    TIMESTAMPTZ,
    last_seen_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    draining_since TIMESTAMPTZ,
    stopped_at     TIMESTAMPTZ
);
CREATE INDEX coordinator_instance_seen_idx ON coordinator_instance (last_seen_at);
