-- crates/store/migrations/0018_tighten_manifest_image_checks.sql
--
-- Closes accepted risk 17 (PROJECT-STATE.md #17): the shipped CHECK
-- (0003_registry.sql) is `image LIKE '%@sha256:%'`, a substring match --
-- `foo@sha256:` and `foo@sha256:not-hex` both satisfy it. This tightens
-- all three manifest tables' image CHECKs to the exact pattern their JSON
-- Schema already enforces (crates/proto/schemas/manifest-{tool,capability,
-- channel}.schema.json): `^[^\s]+@sha256:[a-f0-9]{64}$`, a real
-- lowercase-hex SHA-256 digest. Postgres's `~` operator uses Advanced
-- Regular Expressions by default, which (unlike POSIX ERE) understands
-- `\s`, so this is a direct translation of the schema's pattern.
--
-- Constraint names are kept IDENTICAL to Postgres's auto-generated
-- originals for an inline column CHECK (`<table>_<column>_check`).
-- `relax_tool_image_check_for_local_images`
-- (e2e/tests/support/mod.rs:207-215) drops and re-adds
-- `tool_manifest_image_check` BY NAME, in the throwaway e2e database only,
-- to admit locally-built `:e2e` images. A renamed constraint here would
-- silently break that widen-back-down -- the e2e database would end up
-- back on today's loose substring check with no test failing to say so.
--
-- An installation that already holds rows the old substring check let
-- through (a genuine possibility -- that's the whole point of risk 17)
-- would otherwise crash-loop on the bare ADD CONSTRAINT below with an
-- opaque "check constraint is violated by some row" error naming neither
-- the table nor the offending row. Fail closed but name names: collect
-- every non-conforming row across all three tables up front and abort with
-- an explicit list before touching any constraint. Deliberately NOT using
-- ADD CONSTRAINT ... NOT VALID: that would leave a floating-tag row live
-- and just stop validating *new* writes -- exactly the hole this migration
-- exists to close.
-- Offenders beyond the first 20 are summarised as "...and N more" rather
-- than listed -- an installation with thousands of pre-existing
-- non-conforming rows must not turn this exception's message into a
-- multi-megabyte wall of text. `offender_count` itself stays exact (every
-- row is still counted, just not all of them printed).
DO $$
DECLARE
    offender RECORD;
    offenders text := '';
    offender_count int := 0;
    shown_count int := 0;
    max_shown constant int := 20;
BEGIN
    FOR offender IN
        SELECT 'tool_manifest' AS tbl, name AS ident, image FROM tool_manifest
            WHERE image !~ '^[^\s]+@sha256:[a-f0-9]{64}$'
        UNION ALL
        SELECT 'capability_manifest', name, image FROM capability_manifest
            WHERE image !~ '^[^\s]+@sha256:[a-f0-9]{64}$'
        UNION ALL
        SELECT 'channel_manifest', type, image FROM channel_manifest
            WHERE image !~ '^[^\s]+@sha256:[a-f0-9]{64}$'
        ORDER BY 1, 2
    LOOP
        offender_count := offender_count + 1;
        IF shown_count < max_shown THEN
            offenders := offenders || format(E'\n  - %s %s: image = %L', offender.tbl, offender.ident, offender.image);
            shown_count := shown_count + 1;
        END IF;
    END LOOP;

    IF offender_count > shown_count THEN
        offenders := offenders || format(E'\n  ...and %s more', offender_count - shown_count);
    END IF;

    IF offender_count > 0 THEN
        RAISE EXCEPTION 'migration 0018 cannot tighten the image CHECK: % row(s) have an image that is not a real digest-pinned reference (^[^\s]+@sha256:[a-f0-9]{64}$). Fix or delete these rows before upgrading:%', offender_count, offenders;
    END IF;
END $$;

ALTER TABLE tool_manifest DROP CONSTRAINT tool_manifest_image_check;
ALTER TABLE tool_manifest ADD CONSTRAINT tool_manifest_image_check
    CHECK (image ~ '^[^\s]+@sha256:[a-f0-9]{64}$');

ALTER TABLE capability_manifest DROP CONSTRAINT capability_manifest_image_check;
ALTER TABLE capability_manifest ADD CONSTRAINT capability_manifest_image_check
    CHECK (image ~ '^[^\s]+@sha256:[a-f0-9]{64}$');

ALTER TABLE channel_manifest DROP CONSTRAINT channel_manifest_image_check;
ALTER TABLE channel_manifest ADD CONSTRAINT channel_manifest_image_check
    CHECK (image ~ '^[^\s]+@sha256:[a-f0-9]{64}$');
