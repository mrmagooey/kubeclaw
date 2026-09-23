-- crates/store/migrations/0015_inbound_seen.sql
--
-- M2d spec §3/§4 (M7): inbound dedupe for at-least-once channels (Matrix's
-- `/sync` can redeliver an event the adapter already forwarded, e.g. after
-- a reconnect that resumes from an older `since` token). The gate is one
-- atomic `INSERT ... ON CONFLICT DO NOTHING RETURNING` against this table,
-- called by `kubeclaw_store::inbound::mark_inbound_seen` after verification
-- succeeds and immediately before a turn starts (`crates/coordinator/src/
-- channel/mod.rs`) -- never before verification, so a rejected/forged
-- delivery can never burn a real dedupe key.
CREATE TABLE inbound_seen (
    channel_instance_id TEXT NOT NULL REFERENCES channel_instance(id) ON DELETE CASCADE,
    dedupe_key          TEXT NOT NULL,
    seen_at             TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (channel_instance_id, dedupe_key)
);
