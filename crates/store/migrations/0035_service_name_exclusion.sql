-- crates/store/migrations/0035_service_name_exclusion.sql
--
-- Service-name exclusion between the operator namespace (owner_user_id IS NULL) and every user namespace
-- (docs/specs/2026-10-10-v2-secret-backends.md section 3): an operator service and a user service may not share a name.
-- UNIQUE (owner_user_id, name) only covers one namespace, so two concurrent creates (operator X, user X) could both pass an
-- application check-then-insert. This trigger serialises same-name inserts with a TRANSACTION-scoped advisory lock (released at
-- commit/rollback, never held by a session) and then re-checks the other namespace with a fresh statement snapshot.
-- It raises unique_violation so the store maps it to StoreError::Conflict like any other name clash.
CREATE FUNCTION service_name_exclusion() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_advisory_xact_lock(hashtext('service-name:' || NEW.name));
    IF NEW.owner_user_id IS NULL THEN
        IF EXISTS (SELECT 1 FROM service WHERE name = NEW.name AND owner_user_id IS NOT NULL) THEN
            RAISE EXCEPTION 'a user service already has the name %', NEW.name USING ERRCODE = 'unique_violation';
        END IF;
    ELSE
        IF EXISTS (SELECT 1 FROM service WHERE name = NEW.name AND owner_user_id IS NULL) THEN
            RAISE EXCEPTION 'an operator service already has the name %', NEW.name USING ERRCODE = 'unique_violation';
        END IF;
    END IF;
    RETURN NEW;
END
$$;

CREATE TRIGGER service_name_exclusion BEFORE INSERT ON service
    FOR EACH ROW EXECUTE FUNCTION service_name_exclusion();
