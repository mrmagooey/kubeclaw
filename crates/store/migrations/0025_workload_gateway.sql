-- Workload gateway (docs/specs/2026-10-02-v2-capability-composition.md §4.3,
-- decisions D6, D7, D9, D13). Additive only: new columns with defaults, a
-- widened CHECK, two triggers, and one data seed.
--
-- D9 seeds `invoke llm:messages` (a valid `kind:name` resource string per
-- rbac::valid_resource_string), NOT the decision log's bare `llm`, which is
-- not a valid grant. The empty `unverified-ceiling` role (0023) matches no
-- row of the seed query and stays empty.

-- user kind + token epoch (D6)
ALTER TABLE "user"
  ADD COLUMN kind TEXT NOT NULL DEFAULT 'human' CHECK (kind IN ('human','service')),
  ADD COLUMN token_epoch INTEGER NOT NULL DEFAULT 0,
  ADD CONSTRAINT user_service_no_password CHECK (kind = 'human' OR password_hash IS NULL),
  ADD CONSTRAINT user_service_name CHECK (kind = 'human' OR username ~ '^svc:[a-z0-9_]+$');
-- DB-level refusal of the human auth paths (defence in depth under the
-- application checks in §4.10): a service principal may not gain an
-- identity row or a group membership.
CREATE FUNCTION refuse_service_principal() RETURNS trigger AS $$
BEGIN
  IF (SELECT kind FROM "user" WHERE id = NEW.user_id) = 'service' THEN
    RAISE EXCEPTION 'service principals cannot have % rows', TG_TABLE_NAME;
  END IF; RETURN NEW; END $$ LANGUAGE plpgsql;
CREATE TRIGGER identity_no_service BEFORE INSERT OR UPDATE ON identity
  FOR EACH ROW EXECUTE FUNCTION refuse_service_principal();
CREATE TRIGGER group_member_no_service BEFORE INSERT OR UPDATE ON group_member
  FOR EACH ROW EXECUTE FUNCTION refuse_service_principal();
-- `kind` is immutable after insert: flipping a human into a service principal
-- (or back) would bypass every insert-time check above.
CREATE FUNCTION refuse_user_kind_change() RETURNS trigger AS $$
BEGIN
  RAISE EXCEPTION 'user.kind is immutable'; END $$ LANGUAGE plpgsql;
CREATE TRIGGER user_kind_immutable BEFORE UPDATE OF kind ON "user"
  FOR EACH ROW EXECUTE FUNCTION refuse_user_kind_change();

-- manifest `uses` (D7)
ALTER TABLE tool_manifest       ADD COLUMN uses JSONB NOT NULL DEFAULT '{"llm":false,"capabilities":[]}';
ALTER TABLE capability_manifest ADD COLUMN uses JSONB NOT NULL DEFAULT '{"llm":false,"capabilities":[]}';

-- audit attribution (D13)
ALTER TABLE authz_audit ADD COLUMN via TEXT;

-- quota kind (widened exactly as 0007 widened it)
ALTER TABLE quota_bucket DROP CONSTRAINT quota_bucket_kind_check;
ALTER TABLE quota_bucket ADD CONSTRAINT quota_bucket_kind_check CHECK (kind IN
  ('llm_turn','tool_invocation','schedule_create','schedule_fire','llm_call'));

-- D9: explicit `llm` grant. Every role that already grants any tool:/capability:
-- invoke gets `invoke llm:messages`, so nothing that could use a tool silently
-- loses nested-LLM access on upgrade -- and, equally, so the grant is a visible
-- row an operator can remove (risk 117).
DO $$ DECLARE r RECORD; n BIGINT; BEGIN
  FOR r IN SELECT DISTINCT ro.id, ro.name FROM role ro JOIN role_permission p ON p.role_id = ro.id
           WHERE p.verb = 'invoke' AND (p.resource LIKE 'tool:%' OR p.resource LIKE 'capability:%')
  LOOP
    INSERT INTO role_permission (role_id, verb, resource) VALUES (r.id, 'invoke', 'llm:messages')
      ON CONFLICT DO NOTHING;
    -- Only claim the grant when this INSERT actually made it (a role that
    -- already held `invoke llm:messages` conflicts and inserts nothing).
    GET DIAGNOSTICS n = ROW_COUNT;
    IF n > 0 THEN
      RAISE NOTICE 'D9: granted invoke llm:messages to role %', r.name;
    END IF;
  END LOOP; END $$;
