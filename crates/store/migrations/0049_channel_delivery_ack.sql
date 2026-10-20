-- crates/store/migrations/0049_channel_delivery_ack.sql
--
-- #155 durable channel delivery with acknowledgement (docs/specs/2026-10-19-v2-channel-delivery-ack.md section 5).
-- `channel_instance.acks` is the latest Register's `Features.acks`; the coordinator caches it per instance.
-- `channel_outbound` holds the proto-encoded OutboundEnd of an `acks` instance until the adapter acknowledges it (the ack
-- DELETEs the row, so no reply text outlives delivery). A failure or expiry sets `state`/`done_at` and nulls `end_frame`.
ALTER TABLE channel_instance ADD COLUMN acks BOOLEAN NOT NULL DEFAULT false;

CREATE TABLE channel_outbound (
    id                  BIGSERIAL PRIMARY KEY,
    channel_instance_id TEXT NOT NULL REFERENCES channel_instance(id) ON DELETE CASCADE,
    turn_id             TEXT NOT NULL,
    conversation_ref    TEXT NOT NULL,
    end_frame           BYTEA,
    state               TEXT NOT NULL DEFAULT 'pending' CHECK (state IN ('pending', 'failed', 'expired')),
    attempts            INT NOT NULL DEFAULT 0,
    next_resend_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    failure_code        TEXT,
    failure_message     TEXT,
    enqueued_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    done_at             TIMESTAMPTZ,
    UNIQUE (channel_instance_id, turn_id),
    CHECK (state <> 'pending' OR end_frame IS NOT NULL)
);
CREATE INDEX channel_outbound_pending_idx ON channel_outbound (channel_instance_id, id) WHERE state = 'pending';
CREATE INDEX channel_outbound_resend_idx ON channel_outbound (next_resend_at) WHERE state = 'pending';
-- The erase transaction matches rows by (instance, conversation_ref).
CREATE INDEX channel_outbound_ref_idx ON channel_outbound (channel_instance_id, conversation_ref);
-- The pruner scans finished rows by age.
CREATE INDEX channel_outbound_done_idx ON channel_outbound (done_at) WHERE state <> 'pending';
