-- crates/store/migrations/0021_attachments.sql
--
-- A1: bytea, not a PVC -- a PVC is RWO (pins the coordinator to one node,
-- blocks multi-replica) and needs a second GC system kept in sync with
-- the database; bytea reuses the only datastore the coordinator already
-- reaches, bounded by A2's 5 MiB per-attachment ceiling.
--
-- A7: `channel_instance_id` is plain TEXT with NO FK to `channel_instance`
-- -- deleting a channel instance must never cascade into (or be blocked
-- by) referenced conversation history. GC is the opportunistic sweep in
-- `sweep_orphaned_blobs`, not a foreign-key cascade.
CREATE TABLE blob (
    channel_instance_id TEXT NOT NULL,
    sha256      TEXT NOT NULL CHECK (sha256 ~ '^[0-9a-f]{64}$'),
    mime        TEXT NOT NULL,
    size        BIGINT NOT NULL CHECK (size > 0 AND size <= 5242880),
    bytes       BYTEA NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (channel_instance_id, sha256)
);

-- A6: binds a stored message to the blobs its reference blocks name.
-- `message_id` cascades with its message (a message can never outlive
-- its own attachment bindings); `(channel_instance_id, sha256)` RESTRICTs
-- against `blob` -- a still-referenced blob cannot be deleted, which is
-- exactly what makes the orphan sweep below safe to run unconditionally.
CREATE TABLE message_attachment (
    message_id  BIGINT NOT NULL REFERENCES message(id) ON DELETE CASCADE,
    channel_instance_id TEXT NOT NULL,
    sha256      TEXT NOT NULL,
    ord         INT NOT NULL,
    PRIMARY KEY (message_id, ord),
    FOREIGN KEY (channel_instance_id, sha256) REFERENCES blob (channel_instance_id, sha256) ON DELETE RESTRICT
);
