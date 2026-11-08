-- Conversation context for capabilities (docs/specs/2026-10-30-v2-conversation-context.md sections 4.4, 6, 18).
-- conversation.kind: 1 DIRECT, 2 GROUP, NULL unknown (pre-migration rows read as "group"); written monotonically by record_kind.
-- message.native_message_id / retracted_at: the adapter's id for a USER row and the tombstone time; the row is never deleted.
-- conversation.retraction_epoch: bumped by every tombstone; a summary computed before it is discarded.
-- pending_retraction: retractions whose message is not stored yet (24 h, swept).
-- Locking: every ADD COLUMN is nullable or has a constant default (metadata-only on PG 11+); the index is partial and starts empty.
ALTER TABLE conversation ADD COLUMN kind smallint NULL CHECK (kind IN (1, 2));
ALTER TABLE conversation ADD COLUMN retraction_epoch integer NOT NULL DEFAULT 0;
ALTER TABLE message ADD COLUMN native_message_id text NULL;
ALTER TABLE message ADD COLUMN retracted_at timestamptz NULL;
CREATE INDEX message_native_message_idx ON message (conversation_id, native_message_id)
    WHERE native_message_id IS NOT NULL;
CREATE TABLE pending_retraction (
    channel_instance_id text NOT NULL REFERENCES channel_instance(id) ON DELETE CASCADE,
    conversation_ref    text NOT NULL,
    native_message_id   text NOT NULL,
    created_at          timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (channel_instance_id, conversation_ref, native_message_id)
);
CREATE INDEX pending_retraction_created_idx ON pending_retraction (created_at);
