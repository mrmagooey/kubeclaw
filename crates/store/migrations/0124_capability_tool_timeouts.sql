-- docs/specs/2026-12-24-v2-long-running-tools.md LT2, LT25: per-tool capability call timeouts, and a wider profile iteration bound.
-- tool_timeouts: {"<raw tool name>": <seconds 1..=3600>}; the admin route validates keys and values, readers are lenient. Empty = every tool keeps the default 120 s.
ALTER TABLE capability_manifest
    ADD COLUMN tool_timeouts JSONB NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(tool_timeouts) = 'object');
COMMENT ON COLUMN capability_manifest.tool_timeouts IS '{tool: seconds 1..3600}: per-tool tools/call timeout, capped by KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS; {} = default 120 s';

-- The inline CHECK of migration 0072 (generated name). The operator ceiling KUBECLAW_AGENT_MAX_ITERATIONS (1..=100) is what the admin route and the run enforce.
ALTER TABLE agent_profile DROP CONSTRAINT agent_profile_max_iterations_check;
ALTER TABLE agent_profile ADD CONSTRAINT agent_profile_max_iterations_check CHECK (max_iterations BETWEEN 1 AND 100);
