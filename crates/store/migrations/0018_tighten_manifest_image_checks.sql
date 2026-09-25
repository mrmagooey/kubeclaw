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
ALTER TABLE tool_manifest DROP CONSTRAINT tool_manifest_image_check;
ALTER TABLE tool_manifest ADD CONSTRAINT tool_manifest_image_check
    CHECK (image ~ '^[^\s]+@sha256:[a-f0-9]{64}$');

ALTER TABLE capability_manifest DROP CONSTRAINT capability_manifest_image_check;
ALTER TABLE capability_manifest ADD CONSTRAINT capability_manifest_image_check
    CHECK (image ~ '^[^\s]+@sha256:[a-f0-9]{64}$');

ALTER TABLE channel_manifest DROP CONSTRAINT channel_manifest_image_check;
ALTER TABLE channel_manifest ADD CONSTRAINT channel_manifest_image_check
    CHECK (image ~ '^[^\s]+@sha256:[a-f0-9]{64}$');
