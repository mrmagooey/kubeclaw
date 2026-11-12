-- crates/store/migrations/0031_workload_identity.sql
--
-- G6a workload identity (docs/specs/2026-10-07-v2-workload-identity.md §6). An externally-deployed capability declares
-- the Kubernetes namespace and ServiceAccount it runs under; the gateway's token exchange maps a verified
-- ServiceAccount to exactly ONE capability through the partial unique index below.
-- Locking: ALTER TABLE takes a brief ACCESS EXCLUSIVE lock on a tiny table (one row per capability) and the index
-- build is trivial. Every existing row satisfies every CHECK (both columns NULL). No backfill.
ALTER TABLE capability_manifest
  ADD COLUMN workload_namespace       TEXT,
  ADD COLUMN workload_service_account TEXT,
  ADD CONSTRAINT capability_workload_both_or_neither CHECK (
    (workload_namespace IS NULL) = (workload_service_account IS NULL)),
  ADD CONSTRAINT capability_workload_namespace_shape CHECK (
    workload_namespace IS NULL OR (char_length(workload_namespace) <= 63
      AND workload_namespace ~ '^[a-z0-9]([-a-z0-9]*[a-z0-9])?$')),
  ADD CONSTRAINT capability_workload_sa_shape CHECK (
    workload_service_account IS NULL OR (char_length(workload_service_account) <= 253
      AND workload_service_account ~ '^[a-z0-9]([-a-z0-9]*[a-z0-9])?(\.[a-z0-9]([-a-z0-9]*[a-z0-9])?)*$'));

-- Race-safe uniqueness (round-2 (f)); the exchange's mapping lookup is the same index.
CREATE UNIQUE INDEX capability_manifest_workload_idx
  ON capability_manifest (workload_namespace, workload_service_account)
  WHERE workload_namespace IS NOT NULL;
