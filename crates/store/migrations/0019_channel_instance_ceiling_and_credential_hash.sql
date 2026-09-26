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
--
-- Fix round 1 (security): the offending value here, before this migration
-- runs, is the LIVE PLAINTEXT bearer secret -- unlike 0018's `image`
-- column, this is not safe to print. The `offender` cursor below is
-- declared to select `id` ONLY, never `credential_ref`: there is no
-- variable anywhere in this block bound to the credential's value, so
-- there is nothing for a `RAISE`/`format()` call to leak even by mistake.
-- Only the instance id is ever appended to `offenders`, capped at the
-- first 20 with an exact "...and N more" tail, mirroring 0018's own
-- offender-summary shape.
DO $$
DECLARE
    offender RECORD;
    offenders text := '';
    offender_count int := 0;
    shown_count int := 0;
    max_shown constant int := 20;
BEGIN
    FOR offender IN
        SELECT id FROM channel_instance
            WHERE credential_ref IS NOT NULL
              AND credential_ref !~ '^[a-f0-9]{64}$'
        ORDER BY id
    LOOP
        offender_count := offender_count + 1;
        IF shown_count < max_shown THEN
            offenders := offenders || format(E'\n  - %s', offender.id);
            shown_count := shown_count + 1;
        END IF;
    END LOOP;

    IF offender_count > shown_count THEN
        offenders := offenders || format(E'\n  ...and %s more', offender_count - shown_count);
    END IF;

    IF offender_count > 0 THEN
        RAISE NOTICE 'migration 0019: nulling % channel_instance row(s) whose credential_ref is not a 64-hex digest (values are never logged -- they may be live bearer secrets):%',
            offender_count, offenders;
        UPDATE channel_instance
            SET credential_ref = NULL
            WHERE credential_ref IS NOT NULL
              AND credential_ref !~ '^[a-f0-9]{64}$';
    END IF;
END $$;

ALTER TABLE channel_instance ADD CONSTRAINT channel_instance_credential_ref_check
    CHECK (credential_ref IS NULL OR credential_ref ~ '^[a-f0-9]{64}$');
