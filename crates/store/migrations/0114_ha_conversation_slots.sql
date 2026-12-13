-- Conversation slots in Postgres (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D9, HA-D10).
--
-- One `running` turn row per conversation key is the slot: a unique partial index refuses a second one, so two coordinator replicas can
-- never run two turns of one conversation. `queued` rows wait in the database in `queue_seq` order; `admitted_by` names the replica that
-- holds a queued row's waiter (NULL = claimable by any replica); `owner_subject` is the anonymous subject of an inbound row (the
-- per-owner queue cap and `/stop` need it after the payload is nulled). The trigger sends `kc_queue` (payload = hash of the key, built
-- as in `kubeclaw_store::turn_slot::key_hash`) when a running or queued row leaves; the notify commits with the writer's transaction.

-- Operator notes (this migration rewrites data; read before upgrading):
--  * The dedupe step ends the older duplicate `running` rows `interrupted` with NO End frame and no end routing: nothing is sent to the
--    channel for those turns, and the `kc_queue` trigger below does not exist yet when it runs.
--  * The `queue_seq` backfill rewrites EVERY `turn` row (ended ones too), so on a large table it takes a table-wide write and the
--    space of a full row rewrite; run it in a maintenance window.

-- 1. Dedupe. A key may already hold several `running` rows (a crash window of the old in-memory-only slot). Keep the newest by
--    (started_at, id) and end the others `interrupted`, so the unique index below can be created. A running row has started_at set by
--    every writer; created_at is the fallback for hand-edited data.
UPDATE turn SET state = 'ended', end_reason = 'interrupted', ended_at = now(), payload = NULL
WHERE id IN (
    SELECT id FROM (
        SELECT id, row_number() OVER (
            PARTITION BY channel_instance_id, conversation_ref
            ORDER BY COALESCE(started_at, created_at) DESC, id DESC
        ) AS rn
        FROM turn WHERE state = 'running'
    ) ranked WHERE rn > 1
);

-- 2. The `maintenance` kind: a slot holder with no inbound or scheduled turn (retention, conversation delete, erase, orphan heal).
ALTER TABLE turn DROP CONSTRAINT turn_kind_check;
ALTER TABLE turn ADD CONSTRAINT turn_kind_check
    CHECK (kind IN ('inbound', 'scheduled', 'task_result', 'task_group_result', 'maintenance'));

-- 3. queue_seq: the only order of queued rows. Existing rows are numbered by creation order.
ALTER TABLE turn ADD COLUMN queue_seq bigint;
UPDATE turn SET queue_seq = ranked.rn
FROM (SELECT id, row_number() OVER (ORDER BY created_at, id) AS rn FROM turn) ranked
WHERE turn.id = ranked.id;
CREATE SEQUENCE turn_queue_seq;
SELECT setval('turn_queue_seq', COALESCE((SELECT max(queue_seq) FROM turn), 0) + 1, false);
ALTER TABLE turn
    ALTER COLUMN queue_seq SET DEFAULT nextval('turn_queue_seq'),
    ALTER COLUMN queue_seq SET NOT NULL;
ALTER SEQUENCE turn_queue_seq OWNED BY turn.queue_seq;

-- 4. Hand-off columns. No foreign keys: a replica's or a principal's removal must not fail on, or rewrite, a row.
ALTER TABLE turn
    ADD COLUMN admitted_by uuid,
    ADD COLUMN owner_subject text;

-- 5. The slot and the queue head lookup.
CREATE UNIQUE INDEX turn_one_running_per_conversation_idx ON turn (channel_instance_id, conversation_ref)
    WHERE state = 'running';
CREATE INDEX turn_queue_head_idx ON turn (channel_instance_id, conversation_ref, queue_seq)
    WHERE state = 'queued';

-- 6. kc_queue: a running or queued row left its state (ended, or deleted). Sent by trigger so every ender is covered.
CREATE FUNCTION turn_notify_slot_free() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    i text := OLD.channel_instance_id;
    r text := OLD.conversation_ref;
BEGIN
    PERFORM pg_notify(
        'kc_queue',
        encode(sha256(convert_to(octet_length(i)::text || ':' || i || ':' || r, 'UTF8')), 'hex')
    );
    RETURN NULL;
END
$$;

CREATE TRIGGER turn_slot_free_on_end AFTER UPDATE OF state ON turn
    FOR EACH ROW WHEN (OLD.state IN ('running', 'queued') AND NEW.state = 'ended')
    EXECUTE FUNCTION turn_notify_slot_free();
CREATE TRIGGER turn_slot_free_on_delete AFTER DELETE ON turn
    FOR EACH ROW WHEN (OLD.state IN ('running', 'queued'))
    EXECUTE FUNCTION turn_notify_slot_free();
