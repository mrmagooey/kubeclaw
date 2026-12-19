-- Presence, one ordered outbox and credential revocation for active/active coordinators
-- (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D15, HA-D16, HA-D18).
--
-- `channel_session`: one row per attached adapter session, written by the replica that holds the stream. The CURRENT session of a channel
-- instance is the row of a live replica (`coordinator_instance` alive predicate) with the highest `attach_seq`; an older session stays
-- attached and receives nothing from the outbox. The replica reference has no cascade: a replica row cannot be deleted before its sessions
-- (the prune removes sessions first, HA-D15). The channel_instance cascade removes sessions with the instance.
--
-- `channel_outbound` becomes the one ordered outbox per instance: `kind` and `seq` widen the unique key, `redeliver` marks the rows kept
-- until the adapter acks (End rows of `acks` adapters); every other row is claimed before it is sent (`claimed_by`, `sent_at`, state
-- `sent`). `end_frame` keeps its name and holds the proto-encoded frame of the row's kind.
--
-- `credential_generation` changes on every rotation: the cheap marker the revocation signal and its poll compare.

CREATE SEQUENCE channel_session_attach_seq;

CREATE TABLE channel_session (
    session_id          uuid PRIMARY KEY,
    channel_instance_id text NOT NULL REFERENCES channel_instance(id) ON DELETE CASCADE,
    instance            uuid NOT NULL REFERENCES coordinator_instance(id),
    attach_seq          bigint NOT NULL DEFAULT nextval('channel_session_attach_seq') UNIQUE,
    features            jsonb NOT NULL,
    credential_hash     text NOT NULL,
    attached_at         timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX channel_session_instance_idx ON channel_session (channel_instance_id, attach_seq DESC);
CREATE INDEX channel_session_replica_idx ON channel_session (instance);

ALTER TABLE channel_instance ADD COLUMN credential_generation bigint NOT NULL DEFAULT 0;

ALTER TABLE channel_outbound
    ADD COLUMN kind text NOT NULL DEFAULT 'end'
        CHECK (kind IN ('start', 'end', 'approval_request', 'approval_resolved', 'redact')),
    ADD COLUMN seq integer NOT NULL DEFAULT 0,
    ADD COLUMN redeliver boolean NOT NULL DEFAULT true,
    ADD COLUMN sent_at timestamptz,
    ADD COLUMN claimed_by uuid;

UPDATE channel_outbound SET sent_at = enqueued_at WHERE attempts > 0;

ALTER TABLE channel_outbound DROP CONSTRAINT channel_outbound_state_check;
ALTER TABLE channel_outbound
    ADD CONSTRAINT channel_outbound_state_check CHECK (state IN ('pending', 'sent', 'failed', 'expired'));

ALTER TABLE channel_outbound DROP CONSTRAINT channel_outbound_channel_instance_id_turn_id_key;
ALTER TABLE channel_outbound
    ADD CONSTRAINT channel_outbound_frame_key UNIQUE (channel_instance_id, turn_id, kind, seq);
