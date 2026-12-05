-- crates/store/migrations/0101_agent_run_api_key.sql
-- docs/specs/2026-12-05-v2-tool-call-api.md section 7: which API key started an API run or a direct tool call. NULL for a run
-- started with a session, by a model or by a capability. The NAME is a snapshot taken at the start, so the attribution outlives the
-- key (a key row goes with its user, and a revoked key keeps its row but may be recreated under another name). Never the key itself.
-- Not a foreign key, for the same reason.
ALTER TABLE agent_run ADD COLUMN api_key_id UUID;
ALTER TABLE agent_run ADD COLUMN api_key_name TEXT;
ALTER TABLE agent_run ADD CONSTRAINT agent_run_api_key_shape CHECK ((api_key_id IS NULL) = (api_key_name IS NULL));
