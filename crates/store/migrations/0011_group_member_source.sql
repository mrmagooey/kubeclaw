-- crates/store/migrations/0011_group_member_source.sql

-- Provenance for a group membership: who put it there.
--
-- Without this, IdP group sync cannot express "remove the memberships this
-- issuer previously granted, and leave everything else alone". A full
-- reconcile would delete admin-assigned memberships for any user who also
-- authenticates via OIDC, making the IdP unconditionally authoritative over
-- local administration -- which directly contradicts the requirement this
-- system is built to satisfy ("both local user accounts and oidc
-- integration").
--
-- `'local'` is the default, and every row that already exists becomes
-- `'local'`. That is correct rather than merely convenient: anything already
-- in this table was put there by an administrator, since no sync code has
-- ever existed.
--
-- Values are `'local'` or `'oidc:<issuer>'`. The issuer is part of the value
-- so two identity providers cannot clobber each other's memberships either --
-- each sync only ever deletes rows bearing its own issuer.
ALTER TABLE group_member
    ADD COLUMN source TEXT NOT NULL DEFAULT 'local';

-- Reconcile deletes by (user_id, source) and filters by group_id; this is the
-- index that serves it.
CREATE INDEX group_member_user_source_idx ON group_member (user_id, source);
