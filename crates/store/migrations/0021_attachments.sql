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
-- Fix round 1 (code-quality review): `size = octet_length(bytes)` is
-- defense in depth against a future caller (or a raw SQL statement) storing
-- a `size` that disagrees with `bytes` -- the primary fix is in
-- `insert_blob` itself, which now computes the stored `size` as
-- `octet_length(bytes)` in SQL rather than trusting the caller's `size`
-- argument at all, so this CHECK should never actually fire against
-- anything this crate's own code writes.
CREATE TABLE blob (
    channel_instance_id TEXT NOT NULL,
    sha256      TEXT NOT NULL CHECK (sha256 ~ '^[0-9a-f]{64}$'),
    mime        TEXT NOT NULL,
    size        BIGINT NOT NULL CHECK (size > 0 AND size <= 5242880),
    bytes       BYTEA NOT NULL CHECK (size = octet_length(bytes)),
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (channel_instance_id, sha256)
);

-- Fix round 1: `sweep_orphaned_blobs` filters `blob` on `created_at` on
-- every sweep call (run opportunistically on each upload) -- without this
-- index that's a full seq scan of `blob` every time, matching this crate's
-- convention of a dedicated index for every non-PK-prefix filter/join
-- column (e.g. `message_conversation_idx`, `inbound_seen_seen_at_idx`).
CREATE INDEX blob_created_at_idx ON blob (created_at);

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

-- Fix round 1: `sweep_orphaned_blobs`'s `NOT EXISTS` anti-join looks up
-- `message_attachment` by `(channel_instance_id, sha256)` -- the FK's
-- *referencing* columns, which Postgres never auto-indexes (only the
-- referenced side, `blob`'s own PK, is guaranteed). Without this index,
-- every sweep call also does a full scan of `message_attachment`.
CREATE INDEX message_attachment_channel_instance_sha256_idx
    ON message_attachment (channel_instance_id, sha256);
