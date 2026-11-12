-- crates/store/migrations/0016_inbound_seen_seen_at_idx.sql
--
-- `prune_inbound_seen` (crates/store/src/inbound.rs) runs hourly
-- (`coordinator::channel::run_inbound_pruner`) and filters
-- `WHERE seen_at < now() - $1`. `inbound_seen`'s only existing index is its
-- `(channel_instance_id, dedupe_key)` primary key (0015), which cannot
-- support this scan at all -- every prune tick would be a full table scan.
CREATE INDEX inbound_seen_seen_at_idx ON inbound_seen(seen_at);
