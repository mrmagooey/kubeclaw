-- Scenario review S4-5: the conversation erase overwrites `approval_request.conversation_ref` with the `erased:<uuid>` placeholder for the
-- rows of the conversation that are no longer pending, matching them by (channel_instance, conversation_ref). The existing indexes on those
-- columns are partial (0080: parked pending rows; 0097: rows still carrying a rationale), so without this one every erase scans the whole
-- table, which only the 30-day approval prune shrinks. Plain CREATE INDEX, not CONCURRENTLY: migrations run in a transaction here (see 0097);
-- the one-time build blocks writes to `approval_request` for its duration, at startup before any listener serves. The schedule match of
-- `has_open_work` needs no new index: `schedule_instance_ref_idx` (0044) covers (channel_instance_id, conversation_ref).
CREATE INDEX IF NOT EXISTS approval_request_instance_ref_idx ON approval_request (channel_instance, conversation_ref);
