-- docs/specs/2026-11-08-v2-parallel-tool-calls.md section 10: opt-in concurrency for tool calls within a turn.
-- Defaults keep today's behaviour: nothing runs in parallel.
ALTER TABLE tool_manifest ADD COLUMN parallel_safe BOOLEAN NOT NULL DEFAULT false;
ALTER TABLE capability_manifest ADD COLUMN parallel_tools JSONB NOT NULL DEFAULT '[]';
COMMENT ON COLUMN tool_manifest.parallel_safe IS 'calls may run concurrently with other opted-in calls of one model reply (never when background or approval-gated)';
COMMENT ON COLUMN capability_manifest.parallel_tools IS 'array of the capability''s own tool names (or "*") whose calls may run concurrently with other opted-in calls; hooks are never parallel';
