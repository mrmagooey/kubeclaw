-- crates/store/migrations/0014_channel_verification.sql
--
-- Resolves accepted risk 13 (M2d spec §1/§3, M4): `verified_identity
-- BOOLEAN` let the coordinator infer a verification *scheme* (there was
-- only ever one, OIDC) from a single bit that really only meant "is
-- verification required at all". That conflation stops working the moment
-- a second scheme exists -- M2d's Matrix adapter verifies inbound messages
-- against the homeserver, not an OIDC token, and a boolean has no way to
-- say which. `verification` makes the scheme itself the stored fact:
-- `none` (no verification), `oidc_jwt` (the pre-existing path) or
-- `matrix_event` (M2d, dispatched in `crates/coordinator/src/channel/mod.rs`).
--
-- The backfill is exact and lossless: every existing manifest's boolean
-- maps to exactly one of the two schemes that existed before this
-- migration -- `true` only ever meant "OIDC", never "Matrix", because
-- Matrix verification did not exist yet.
ALTER TABLE channel_manifest ADD COLUMN verification TEXT;
UPDATE channel_manifest SET verification = CASE WHEN verified_identity THEN 'oidc_jwt' ELSE 'none' END;
ALTER TABLE channel_manifest ALTER COLUMN verification SET NOT NULL;
ALTER TABLE channel_manifest ADD CONSTRAINT channel_manifest_verification_check
    CHECK (verification IN ('none','oidc_jwt','matrix_event'));
ALTER TABLE channel_manifest DROP COLUMN verified_identity;
