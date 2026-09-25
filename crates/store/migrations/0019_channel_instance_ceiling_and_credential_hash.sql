-- crates/store/migrations/0019_channel_instance_ceiling_and_credential_hash.sql
--
-- A1: channel_instance.ceiling_role_id is dead. Nothing reads it -- the
-- policy engine's ceiling (crates/policy/src/sql.rs's load_channel_ceiling)
-- is computed from role_binding rows with subject_kind='channel_instance',
-- not from this column. The only non-test writer (seed-e2e-fixture) always
-- writes NULL, and it already establishes a channel's ceiling the real
-- way: via role_binding, through its own grant_resource helper. A column
-- that reads as authoritative but enforces nothing is exactly the
-- "declared rule enforces nothing" defect this project has hit before, so
-- it is dropped outright rather than wired up or duplicated.
ALTER TABLE channel_instance DROP COLUMN ceiling_role_id;

-- A3: credential_ref becomes a SHA-256 hex digest of the bearer secret,
-- compared in constant time (crates/coordinator/src/channel/auth.rs),
-- instead of the secret itself in plaintext. Existing plaintext rows
-- would violate a bare CHECK, so any non-conforming value is NULLED first
-- -- fail closed: that channel instance's credential no longer verifies
-- against anything, and it must be re-minted via rotate. Named-row notice,
-- per migration 0018's precedent (0018 aborts on an offending row; this
-- migration proceeds and nulls it, since a mid-flight abort here would
-- block every OTHER unrelated schema change bundled into the same deploy,
-- and losing a plaintext test/dev credential is a much smaller blast
-- radius than losing a real digest-pinned tool image).
DO $$
DECLARE
    offender RECORD;
    offender_count int := 0;
BEGIN
    FOR offender IN
        SELECT id, credential_ref FROM channel_instance
            WHERE credential_ref IS NOT NULL
              AND credential_ref !~ '^[a-f0-9]{64}$'
        ORDER BY id
    LOOP
        offender_count := offender_count + 1;
        RAISE NOTICE 'migration 0019: nulling channel_instance % -- credential_ref is not a 64-hex digest (was: %)',
            offender.id, offender.credential_ref;
    END LOOP;

    IF offender_count > 0 THEN
        UPDATE channel_instance
            SET credential_ref = NULL
            WHERE credential_ref IS NOT NULL
              AND credential_ref !~ '^[a-f0-9]{64}$';
    END IF;
END $$;

ALTER TABLE channel_instance ADD CONSTRAINT channel_instance_credential_ref_check
    CHECK (credential_ref IS NULL OR credential_ref ~ '^[a-f0-9]{64}$');
