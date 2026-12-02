-- docs/specs/2026-12-02-v2-governance-docs-tests.md 2: partial indexes for the model-rationale scrubs of a conversation erase. The scrub sets
-- `rationale` NULL on `authz_audit` rows reached by run id or by turn id and on `approval_request` rows reached by (instance, ref); without
-- these each erase scans the whole of authz_audit (never pruned on most installs). Only rows that still carry a rationale are indexed, so
-- each index stays small and shrinks as erases and retention scrub rows. Plain CREATE INDEX, not CONCURRENTLY: migrations run in a
-- transaction here (no migration uses sqlx's `-- no-transaction` directive; see 0089). The one-time build scans each table under a lock that
-- blocks writes to it; it runs at startup before any listener serves, and adds that scan time to that one startup.
CREATE INDEX IF NOT EXISTS authz_audit_rationale_run_idx ON authz_audit (agent_run_id) WHERE rationale IS NOT NULL;
CREATE INDEX IF NOT EXISTS authz_audit_rationale_turn_idx ON authz_audit (turn_id) WHERE rationale IS NOT NULL;
CREATE INDEX IF NOT EXISTS approval_request_rationale_conv_idx ON approval_request (channel_instance, conversation_ref) WHERE rationale IS NOT NULL;
