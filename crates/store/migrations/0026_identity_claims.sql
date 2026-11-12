-- Principal claims for workloads (docs/specs/2026-10-04-v2-principal-claims.md §4.5).
-- Additive and nullable: NULL means "declares nothing" (the pre-existing state of
-- every row), so no backfill and no default.
ALTER TABLE tool_manifest       ADD COLUMN identity_claims JSONB;
ALTER TABLE capability_manifest ADD COLUMN identity_claims JSONB;
