-- crates/store/migrations/0104_authz_audit_principal_id_idx.sql
-- `GET /v1/delegated/audit` reads `authz_audit` for a SET of principals (`principal = ANY($1)`), newest first (`ORDER BY id DESC`).
-- `authz_audit_principal_idx (principal, created_at)` cannot give the id order, so the planner sorted every row of the targets.
-- (principal, id) serves the equality and the descending id keyset (`id < cursor`) as a backward range scan per principal.
-- Plain CREATE INDEX: migrations run in a transaction.
CREATE INDEX authz_audit_principal_id_idx ON authz_audit(principal, id);
