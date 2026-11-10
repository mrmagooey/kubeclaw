-- crates/store/migrations/0068_audit_resource_index.sql
-- The admin audit read `GET /admin/audit/authz?resource=...` filters on `authz_audit.resource` and pages newest first (`ORDER BY id DESC`).
-- Until now only the primary key and `authz_audit_principal_idx` existed, so a resource filter walked the whole table backwards; on a
-- ~1.18M-row table that took 645 ms for a common resource and a full scan for a rare one. (resource, id) serves both the equality and
-- the descending id order (an index-only backward range scan per resource). Plain CREATE INDEX: migrations run in a transaction.
CREATE INDEX authz_audit_resource_idx ON authz_audit(resource, id);
