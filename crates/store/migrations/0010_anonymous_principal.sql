-- crates/store/migrations/0010_anonymous_principal.sql

-- The built-in anonymous principal (architecture spec §4.2, §7 step 3): an
-- unresolved identity becomes "a conversation and zero tools", not a
-- rejected turn. This is a REAL `user` row -- not a sentinel UUID that
-- exists only in Rust -- because a sentinel with no backing row breaks the
-- foreign keys `conversation` and `authz_audit`/`quota_bucket` hang off of
-- `user.id`. Holding zero grants (no `role_binding` row is inserted here,
-- deliberately) is what makes "zero tools" fall out of the normal ceiling
-- RBAC intersection in the turn loop, with no special-cased principal
-- anywhere else in that code.
--
-- `ON CONFLICT DO NOTHING` makes re-running this migration (or seeding a
-- database that already has it, e.g. in a test fixture) a no-op rather than
-- a unique-violation error.
INSERT INTO "user" (id, username, status)
VALUES ('00000000-0000-0000-0000-000000000001', 'anonymous', 'active')
ON CONFLICT (id) DO NOTHING;
