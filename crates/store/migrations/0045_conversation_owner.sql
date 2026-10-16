-- crates/store/migrations/0045_conversation_owner.sql
--
-- #51 conversation ownership (docs/specs/2026-10-15-v2-deferred-adapter-issues.md S1, D6). NULL = shared (every row that
-- exists at upgrade, and every conversation not created by a verified oidc_jwt 1:1 Inbound). ON DELETE CASCADE matches
-- every other per-user table (D15): deleting a user row deletes the conversations it owns.
ALTER TABLE conversation
    ADD COLUMN owner_principal UUID NULL REFERENCES "user"(id) ON DELETE CASCADE;
CREATE INDEX conversation_owner_idx ON conversation (owner_principal) WHERE owner_principal IS NOT NULL;
COMMENT ON COLUMN conversation.owner_principal IS 'NULL = shared; set only on insert by a verified oidc_jwt non-GROUP Inbound';
