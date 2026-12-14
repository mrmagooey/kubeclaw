-- Tool-call approvals decided through Postgres rows (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D12, HA-D13).
--
-- Any coordinator replica can decide an approval a turn on another replica waits on, so every approval transition writes an ordered event
-- and wakes the owner. `owner_subject` is the channel-native identity of an anonymous owner (NULL never matches one: fail closed); the live
-- code index serves `/approve CODE` over pending rows of a conversation (the 0080 index stays for parked ones).
--
-- Event ids come from `approval_event_id_seq` INSIDE `pg_advisory_xact_lock`, and the writer is a DEFERRED constraint trigger, so the lock
-- is taken at COMMIT (a long park transaction never holds it) and id order equals commit order: a reader never sees id N+1 without N.
-- A lock wait over 2 s aborts the whole write (fail closed). No foreign key, as on the rest of this family (0070): erase never blocks.
-- The payload carries no content: the stream renders the current row.

ALTER TABLE approval_request ADD COLUMN owner_subject text;

CREATE INDEX approval_request_live_code_idx
    ON approval_request (channel_instance, conversation_ref, channel_code_hash) WHERE state = 'pending';

CREATE SEQUENCE approval_event_id_seq;

CREATE TABLE approval_event (
    id          bigint PRIMARY KEY,
    approval_id uuid NOT NULL,
    kind        text NOT NULL CHECK (kind IN ('created', 'resolved')),
    principal   uuid NOT NULL,
    created_at  timestamptz NOT NULL DEFAULT now(),
    payload     jsonb NOT NULL
);

CREATE INDEX approval_event_created_idx ON approval_event (created_at);

CREATE FUNCTION approval_event_write() RETURNS trigger LANGUAGE plpgsql
SET lock_timeout = '2s'
AS $$
DECLARE
    k text := CASE TG_OP WHEN 'INSERT' THEN 'created' ELSE 'resolved' END;
BEGIN
    PERFORM pg_advisory_xact_lock(hashtextextended('approval_event', 0));
    INSERT INTO approval_event (id, approval_id, kind, principal, created_at, payload)
    VALUES (nextval('approval_event_id_seq'), NEW.id, k, NEW.principal, now(),
            jsonb_build_object('state', NEW.state, 'resolution', NEW.resolution, 'decided_at', NEW.decided_at));
    PERFORM pg_notify('kc_approval', NEW.id::text);
    RETURN NULL;
END;
$$;

CREATE CONSTRAINT TRIGGER approval_event_created AFTER INSERT ON approval_request
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION approval_event_write();

CREATE CONSTRAINT TRIGGER approval_event_resolved AFTER UPDATE OF state ON approval_request
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    WHEN (OLD.state = 'pending' AND NEW.state <> 'pending')
    EXECUTE FUNCTION approval_event_write();
